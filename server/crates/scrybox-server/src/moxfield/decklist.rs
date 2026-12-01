//! Decklist sync (the slow job): re-validate the author and reconcile the
//! list of tracked decks.

use std::collections::HashSet;

use serde_json::Value;

use crate::mfx_payload::{js_to_string, js_truthy};
use crate::moxfield_api::MfxUserInfo;
use crate::AppState;

use super::authors::load_owned_author;
use super::error::SyncError;
use super::mirror::{retire_deck, upsert_tracking_row};
use super::pull::pull_deck_content;
use super::sql::{
    db, exec, opt_string, params_of, query_one, query_rows, report, row_i64, row_str, row_str_of,
    Row,
};

/// Running tallies of one reconciliation pass.
#[derive(Default)]
struct Tally {
    created: i64,
    kept: i64,
}

/// Store the canonical profile fields and clear the author's last error.
fn refresh_author_profile(
    st: &AppState,
    author: &Row,
    user_info: &MfxUserInfo,
) -> Result<(), SyncError> {
    let conn = db(st)?;
    exec(
        &conn,
        "UPDATE moxfield_authors SET display_name = ?, profile_image_url = ?, last_error = NULL WHERE id = ?",
        &params_of(vec![
            Value::String(user_info.display_name.clone()).into(),
            opt_string(user_info.profile_image_url.as_ref()).into(),
            row_i64(author, "id").into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    Ok(())
}

fn is_tracked(st: &AppState, author: &Row, public_id: &str) -> Result<bool, SyncError> {
    let conn = db(st)?;
    Ok(query_one(
        &conn,
        "SELECT id FROM moxfield_decks WHERE author_id = ? AND public_id = ?",
        &params_of(vec![row_i64(author, "id").into(), public_id.into()]),
    )
    .map_err(SyncError::plain)?
    .is_some())
}

/// Brand-new mirror: pull its contents right away rather than waiting for
/// the fast job to notice the unsynced stamp. A failed pull is recorded on
/// the tracking row, not propagated.
async fn initial_pull(
    st: &AppState,
    author: &Row,
    summary: &Value,
    public_id: &str,
) -> Result<(), SyncError> {
    let Err(err) = pull_deck_content(st, author, public_id, None).await else {
        return Ok(());
    };
    let name_for_log = js_to_string(summary.get("name").unwrap_or(&Value::Null));
    tracing::warn!(
        "Moxfield sync: initial content pull for \"{}\" failed: {}",
        name_for_log,
        err.message
    );
    let conn = db(st)?;
    exec(
        &conn,
        "UPDATE moxfield_decks SET last_error = ? WHERE author_id = ? AND public_id = ?",
        &params_of(vec![
            Value::String(err.message).into(),
            row_i64(author, "id").into(),
            public_id.into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    Ok(())
}

/// Upsert every remote summary. Returns `false` when the author was removed
/// mid-sync (the caller answers with the stale report).
async fn reconcile_summaries(
    st: &AppState,
    author: &Row,
    summaries: &[Value],
    tally: &mut Tally,
) -> Result<bool, SyncError> {
    for summary in summaries {
        if !js_truthy(summary.get("publicId")) {
            continue;
        }
        let public_id = row_str_of(summary.get("publicId"));
        let was_tracked = is_tracked(st, author, &public_id)?;
        let Some(live_tracking) = upsert_tracking_row(st, author, summary).await? else {
            return Ok(false);
        };
        if was_tracked {
            tally.kept += 1;
        } else if live_tracking.get("enabled") != Some(&Value::from(0)) {
            tally.created += 1;
            initial_pull(st, author, summary, &public_id).await?;
        }
    }
    Ok(true)
}

/// Retire tracked decks that vanished on Moxfield; returns how many.
async fn retire_vanished(
    st: &AppState,
    author: &Row,
    summaries: &[Value],
) -> Result<i64, SyncError> {
    let tracked = {
        let conn = db(st)?;
        query_rows(
            &conn,
            "SELECT public_id FROM moxfield_decks WHERE author_id = ?",
            &params_of(vec![row_i64(author, "id").into()]),
        )
        .map_err(SyncError::plain)?
    };
    // JS Set(summaries.map(s => s.publicId)) compared with ===: only string
    // publicIds can ever equal a TEXT row value.
    let remote_ids: HashSet<&str> = summaries
        .iter()
        .filter_map(|s| s.get("publicId").and_then(Value::as_str))
        .collect();
    let mut removed = 0i64;
    for row in &tracked {
        let pid = row_str(row, "public_id").unwrap_or_default();
        if !remote_ids.contains(pid.as_str())
            && retire_deck(st, row_i64(author, "id"), &pid).await?
        {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Re-validate the author on Moxfield and reconcile the list of tracked
/// decks: create mirrors for new decks (and pull their contents right away),
/// retire deleted ones, refresh the stamp on every tracked row.
pub async fn sync_decklist(
    st: &AppState,
    author_id: Option<i64>,
    user: Option<i64>,
) -> Result<Row, SyncError> {
    let author = load_owned_author(st, author_id, user)?;

    // Resolve the canonical username (and pick up profile name changes).
    let api = st.mfx.as_ref();
    let user_name_for_lookup = row_str(&author, "moxfield_user").unwrap_or_default();
    let user_info = api
        .get_user(&user_name_for_lookup)
        .await
        .map_err(SyncError::from_mox)?;
    refresh_author_profile(st, &author, &user_info)?;

    let summaries = api
        .get_author_deck_summaries(&user_info.user_name)
        .await
        .map_err(SyncError::from_mox)?;
    let on_moxfield = Value::from(summaries.len() as i64);
    let mut tally = Tally::default();
    if !reconcile_summaries(st, &author, &summaries, &mut tally).await? {
        return Ok(report([
            ("ok", Value::from(true)),
            ("author", Value::String(user_info.user_name)),
            ("stale", Value::from(true)),
            ("reason", Value::String("author-removed-during-sync".into())),
            ("decks_on_moxfield", on_moxfield),
            ("decks_created", Value::from(tally.created)),
            ("decks_kept", Value::from(tally.kept)),
            ("decks_removed", Value::from(0)),
        ]));
    }
    let removed = retire_vanished(st, &author, &summaries).await?;
    {
        let conn = db(st)?;
        exec(
            &conn,
            "UPDATE moxfield_authors SET last_decklist_sync_at = CURRENT_TIMESTAMP WHERE id = ?",
            &params_of(vec![row_i64(&author, "id").into()]),
        )
        .map_err(SyncError::plain)?;
    }
    Ok(report([
        ("ok", Value::from(true)),
        ("author", Value::String(user_info.user_name)),
        ("decks_on_moxfield", on_moxfield),
        ("decks_created", Value::from(tally.created)),
        ("decks_kept", Value::from(tally.kept)),
        ("decks_removed", Value::from(removed)),
    ]))
}
