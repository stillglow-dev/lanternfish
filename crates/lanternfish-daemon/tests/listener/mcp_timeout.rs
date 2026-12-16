//! R58. Check the search worker's own token across the daemon timeout, rmcp
//! transport and dispatcher. Keep the client connected while observing it.

use super::{limits, start_router};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lanternfish_core::{Engine, fixtures};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::Stop;
use lanternfish_server::alt::{AltBackend, BackendPlan, Found, SearchBackend};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, Ctx, RunOpts, Scope};
use lanternfish_server::error::ToolError;
use lanternfish_server::http::{HttpConfig, router};
use lanternfish_server::principal::{StaticTokens, token_hash_hex};
use lanternfish_server::program::Program;
use lanternfish_server::snapshot::{SpikeSnapshot, StaticSource};
use lanternfish_server::visibility::AllVisible;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(10);
const TOKEN: &str = "mcp-timeout-fixture";

#[derive(Debug)]
struct ObserveCancellation(mpsc::UnboundedSender<Option<Stop>>);

impl SearchBackend for ObserveCancellation {
    fn name(&self) -> &'static str {
        "test"
    }
    fn find(
        &self,
        _ctx: &Ctx,
        _prog: &Program,
        _scope: &Scope,
        opts: &RunOpts,
        _deadline: Duration,
    ) -> Result<Found, ToolError> {
        // The deadline below bounds the test even if cancellation breaks.
        let until = Instant::now() + WAIT;
        assert_eq!(opts.cancel.check(), None);
        loop {
            let stop = opts.cancel.check();
            if stop.is_some() || Instant::now() >= until {
                let _ = self.0.send(stop);
                return Ok(Found::default());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn explain(
        &self,
        _: &Ctx,
        _: &Program,
        _: &Scope,
        _: Duration,
    ) -> Result<BackendPlan, ToolError> {
        Ok(BackendPlan::default())
    }
    fn served_refs(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }
    fn identity_config(&self) -> Map<String, Value> {
        Map::new()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_timeout_cancels_stateless_mcp_search() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = fixtures::build(&dir.path().join("fixtures")).unwrap();
    let index = dir.path().join("index");
    std::fs::create_dir(&index).unwrap();
    SpikeEngine::legacy_d2().index(&manifest, &index).unwrap();
    let snap = SpikeSnapshot::open(&manifest, &index, 1).unwrap();
    let (observed, mut stops) = mpsc::unbounded_channel();
    let clock = Arc::new(ManualClock::fixed());
    let core = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(snap))),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            backend: Some(AltBackend::new(Arc::new(ObserveCancellation(observed)))),
            ..CoreConfig::default()
        },
    );
    let tokens = json!({"tokens": [{
        "blake3": token_hash_hex(TOKEN), "principal": {"id": "alice", "display": "Alice"}
    }]});
    let auth = StaticTokens::from_json_str(&tokens.to_string()).unwrap();
    let app = router(Arc::new(core), Arc::new(auth), &HttpConfig::default());
    let server = start_router(limits(4, 500, 1500, 20_000), None, app).await;

    // rmcp handles per-request negotiation and legacy protocol headers on
    // different stateless JSON paths. Both must reach the running search.
    for version in ["2025-06-18", "2026-07-28"] {
        let mut params = json!({"name": "search_code", "arguments": {"query": "healthHandler"}});
        let mut headers = String::new();
        if version == "2026-07-28" {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": version,
                "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "1"},
                "io.modelcontextprotocol/clientCapabilities": {}
            });
            headers.push_str("Mcp-Method: tools/call\r\nMcp-Name: search_code\r\n");
        }
        let body =
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}).to_string();
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\n\
             Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
             MCP-Protocol-Version: {version}\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut socket = BufReader::new(TcpStream::connect(server.addr).await.unwrap());
        socket
            .get_mut()
            .write_all(request.as_bytes())
            .await
            .unwrap();
        let mut status = String::new();
        tokio::time::timeout(WAIT, socket.read_line(&mut status))
            .await
            .unwrap()
            .unwrap();
        assert!(status.starts_with("HTTP/1.1 503 "), "{version}: {status}");
        assert_eq!(
            tokio::time::timeout(WAIT, stops.recv()).await.unwrap(),
            Some(Some(Stop::Cancelled)),
            "{version}"
        );
        // Cancellation was observed on a connected socket. We can now close
        // its write half and read the complete daemon error without waiting
        // for the HTTP keep-alive timer.
        socket.get_mut().shutdown().await.unwrap();
        let (response, closed) = super::read_all(&mut socket, WAIT).await;
        assert!(closed, "{version}: incomplete timeout response");
        assert!(
            String::from_utf8_lossy(&response).contains(r#""code":"timeout""#),
            "{version}: {}",
            String::from_utf8_lossy(&response)
        );
    }
    server.stop().await;
}
