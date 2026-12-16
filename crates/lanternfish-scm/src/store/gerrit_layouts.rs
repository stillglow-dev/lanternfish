//! Validate saved Gerrit layouts against their live serving rows before
//! loading an adapter or accepting a reader. Inspect and retire under a
//! single write transaction so a concurrent sync cannot replace a row in
//! between validation and reset.

use super::{Result, Store, invalidate_gerrit_layout_tx};
use crate::hosts::gerrit::{STRUCTURE_VERSION, acl::Structure, saved};
use crate::http::same_transport_origin;
use crate::model::{HostId, RepoKey, UnixMillis};
use rusqlite::{TransactionBehavior, params};

#[derive(Default)]
pub(crate) struct VerifiedLayouts {
    pub layouts: Vec<(RepoKey, Structure)>,
    pub dropped: Vec<(RepoKey, &'static str)>,
}

impl Store {
    /// Serve-only deployments can start before any Gerrit adapter. Check
    /// every stored Gerrit host, including hosts omitted by this replica.
    pub fn validate_gerrit_layouts_for_serve(&mut self) -> Result<()> {
        self.verify_gerrit_layouts(None)?;
        Ok(())
    }

    pub(crate) fn verify_gerrit_layouts(
        &mut self,
        host: Option<&HostId>,
    ) -> Result<VerifiedLayouts> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut checked = VerifiedLayouts::default();
        {
            let mut projects = tx.prepare(
                "SELECT r.repo_key, s.version, CASE WHEN octet_length(s.structure_json) <= ?2 THEN s.structure_json END, s.base_url, h.base_url,
                        s.repo_id = r.repo_id AND r.state <> 'gone', m.mode
                 FROM repo r JOIN host h USING (host_id)
                 LEFT JOIN acl_structure s USING (repo_key)
                 LEFT JOIN acl_mode m USING (repo_key)
                 WHERE h.kind = 'gerrit' AND (?1 IS NULL OR h.host_id = ?1)
                   AND (s.repo_key IS NOT NULL OR (m.repo_key IS NOT NULL AND r.perm_state <> 'pending')
                        OR EXISTS (SELECT 1 FROM ref_class c WHERE c.repo_key = r.repo_key))
                 ORDER BY r.repo_key")?;
            let mut classes =
                tx.prepare("SELECT ref_name, class_id FROM ref_class WHERE repo_key = ?1")?;
            let mut rows = projects.query(params![
                host.map(HostId::as_str),
                saved::MAX_LAYOUT_BYTES as i64
            ])?;
            while let Some(row) = rows.next()? {
                let raw_key: String = row.get(0)?;
                let key = RepoKey::decode(&raw_key)?;
                match read_layout(row, &mut classes, &key)? {
                    Ok(layout) => {
                        if host.is_some() {
                            checked.layouts.push((key, layout));
                        }
                    }
                    Err(reason) => checked.dropped.push((key, reason)),
                }
            }
        }
        let now = UnixMillis::now();
        for (key, _) in &checked.dropped {
            invalidate_gerrit_layout_tx(&tx, key, now)?;
        }
        tx.commit()?;
        Ok(checked)
    }
}

/// SQL errors abort the startup transaction. A known-invalid layout can be
/// retired while the remaining projects continue to serve.
fn read_layout(
    row: &rusqlite::Row<'_>,
    classes: &mut rusqlite::Statement<'_>,
    key: &RepoKey,
) -> rusqlite::Result<std::result::Result<Structure, &'static str>> {
    if row.get::<_, Option<i64>>(1)? != Some(STRUCTURE_VERSION) {
        return Ok(Err("version"));
    }
    let saved: String = row.get(3)?;
    let pinned: String = row.get(4)?;
    if !row.get::<_, bool>(5)? || !same_transport_origin(&saved, &pinned) {
        return Ok(Err("identity"));
    }
    let bytes = match row.get_ref(2)? {
        rusqlite::types::ValueRef::Text(bytes) => bytes,
        rusqlite::types::ValueRef::Null => return Ok(Err("size")),
        _ => return Ok(Err("format")),
    };
    let layout = match saved::decode(key, bytes) {
        Ok(layout) => layout,
        Err(reason) => return Ok(Err(reason)),
    };
    if !layout.valid_for_repo(key.repo.as_str()) {
        return Ok(Err("format"));
    }
    if row.get::<_, Option<String>>(6)?.as_deref() != Some(layout.mode.as_str()) {
        return Ok(Err("layout"));
    }
    let mut assignments = classes.query([key.encode()])?;
    while let Some(a) = assignments.next()? {
        if layout.assign.get(&a.get::<_, String>(0)?) != Some(&a.get::<_, String>(1)?) {
            return Ok(Err("classes"));
        }
    }
    Ok(Ok(layout))
}
