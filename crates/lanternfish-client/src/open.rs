//! `lfrg open`: the web UI in the user's own browser, signed in. `lfrg`
//! signs in to the server itself, over its pinned connection, and serves
//! the UI on a per-run name under `.localhost` on a loopback port, to the
//! user's own programs only.

pub mod peer;
