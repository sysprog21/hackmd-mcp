use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use rmcp::schemars;
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use thiserror::Error;

use crate::{
    client::{HackmdClient, HackmdError, Snapshot},
    hash::{body_digest, body_hash, body_hash_from_digest},
    local::{Expect, LocalAccessError, LocalFiles},
    models::Workspace,
    note::reference::{NoteRefError, NoteResolution},
    sync::state::{StateError, TrackedNoteState, timestamp_text},
    sync::{BODY_MAX_BYTES, ChangeState, LocalBodyError, classify_changes, read_local_body},
};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PushStrategy {
    Safe,
    Overwrite,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PushNoteInput {
    /// Absolute path of a Markdown file tracked by an earlier
    /// `hackmd_pull_note`. Its sync record names the note to push to.
    pub(crate) local_path: PathBuf,
    /// Optional cross-check: when given, the push is refused unless this
    /// reference resolves to the note the sync record names. Omit it to save
    /// the lookup.
    pub(crate) note_ref: Option<String>,
    /// Team path (from `hackmd_get_me`) for a direct internal `note_ref`, or
    /// the one team to search for an `s/<shortId>` link. Omitted, a direct ID
    /// is read in the tracked note's own workspace and a short link is
    /// searched for in every workspace; `@owner/slug` URLs name their own.
    /// Without `note_ref`, one naming another workspace than the sync record
    /// is refused.
    #[serde(
        default,
        rename = "team_path",
        alias = "workspace",
        deserialize_with = "crate::models::given"
    )]
    pub(crate) workspace: Option<Workspace>,
    /// Bypass the 60-second account and note-list caches when resolving an
    /// `@owner/slug` or `s/<shortId>` `note_ref`.
    #[serde(default)]
    pub(crate) refresh: bool,
    /// `safe` (default) writes only when the remote still matches the
    /// baseline; `overwrite` replaces the remote body unconditionally.
    #[serde(default = "default_strategy")]
    #[schemars(default = "default_strategy")]
    pub(crate) strategy: PushStrategy,
    /// Required with `strategy: overwrite`.
    #[serde(default)]
    pub(crate) confirm: bool,
    /// After merging a conflict: the `remote_body_hash` that conflict
    /// reported. The safe push then writes the merged file only if the remote
    /// is still exactly the body that was merged, and conflicts again if it
    /// changed since.
    pub(crate) expected_remote_hash: Option<String>,
    /// Required to push a file above 5 MiB.
    #[serde(default)]
    pub(crate) confirm_large_file: bool,
}

const fn default_strategy() -> PushStrategy {
    PushStrategy::Safe
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PushStatus {
    Pushed,
    NothingToPush,
    RemoteChanged,
    Conflict,
}

#[derive(Debug, Serialize)]
pub(crate) struct PushNoteOutput {
    pub(crate) status: PushStatus,
    #[serde(rename = "team_path")]
    pub(crate) workspace: Workspace,
    pub(crate) note_id: String,
    pub(crate) local_path: PathBuf,
    pub(crate) baseline_path: PathBuf,
    /// After a successful push or a no-op, the body hash the local baseline
    /// and the remote last verified as shared, so the caller can confirm the
    /// sync landed without a follow-up `hackmd_get_note` (a concurrent edit
    /// can still move the remote afterwards). Absent on conflict or
    /// `remote_changed`, where `remote_body_hash` is the relevant hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) body_hash: Option<String>,
    /// The note's last-changed timestamp after this push, the same text form
    /// `hackmd_get_note`'s sync state reports: `HackMD`'s millisecond value as
    /// a string, empty when the API omitted it. Absent on conflict or
    /// `remote_changed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) remote_timestamp: Option<String>,
    /// On a conflict, the hash to pass back as `expected_remote_hash` once
    /// the snapshot has been merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) remote_body_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) diff_summary: Option<String>,
    /// On a conflict, the sibling `*.remote.md` just written with the current
    /// remote body, so both sides can be merged without another request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) snapshot_path: Option<PathBuf>,
    /// Why no snapshot was written on a conflict, when one could not be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) snapshot_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) instructions: Option<String>,
    /// The title the body itself gives (front-matter `title:`, or an H1 that
    /// is its first line of text) when it differs from the note's listed
    /// title. `HackMD` never renames a note after its body changes; pass this
    /// as `title` to `hackmd_update_note` if the listing should follow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title_drift: Option<String>,
}

#[derive(Debug, Error)]
pub(crate) enum PushNoteError {
    #[error(transparent)]
    Access(#[from] LocalAccessError),
    #[error(transparent)]
    LocalBody(#[from] LocalBodyError),
    #[error("overwrite strategy requires confirm: true")]
    OverwriteConfirmationRequired,
    #[error(
        "expected_remote_hash guards a safe push; strategy: overwrite ignores the remote, so pass one or the other"
    )]
    OverwriteWithExpectedHash,
    #[error("note_ref resolves to a different note than the one local_path was pulled from")]
    TrackingMismatch,
    #[error(
        "team_path names a different workspace than the one local_path was pulled from; the sync record names the note, so omit team_path"
    )]
    TrackedWorkspaceMismatch,
    #[error(
        "expected_remote_hash must be the remote_body_hash a conflict reported: sha256: and 64 lowercase hex digits"
    )]
    MalformedExpectedHash,
    #[error(
        "HackMD updated note {note_id}, but local sync state could not be persisted; run hackmd_pull_note with overwrite_local: true before the next push"
    )]
    StatePersistenceAfterWrite {
        note_id: String,
        #[source]
        source: Box<StateError>,
    },
    #[error(
        "{} exists and is not the snapshot this tool last wrote, so it was left alone; move it to get a fresh snapshot",
        path.display()
    )]
    SnapshotNotOurs { path: PathBuf },
    #[error(transparent)]
    Reference(#[from] NoteRefError),
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Api(#[from] HackmdError),
}

impl crate::reply::ToolError for PushNoteError {
    fn kind(&self) -> crate::reply::ErrorKind {
        use crate::reply::ErrorKind;

        match self {
            Self::Access(error) => error.kind(),
            Self::LocalBody(error) => error.kind(),
            Self::TrackingMismatch
            | Self::TrackedWorkspaceMismatch
            | Self::MalformedExpectedHash
            | Self::OverwriteWithExpectedHash => ErrorKind::InvalidInput,
            Self::OverwriteConfirmationRequired => ErrorKind::ConfirmationRequired,
            Self::StatePersistenceAfterWrite { .. } => ErrorKind::PartialWrite,
            Self::SnapshotNotOurs { .. } => ErrorKind::LocalAccess,
            Self::Reference(error) => error.kind(),
            Self::State(error) => error.kind(),
            Self::Api(error) => error.kind(),
        }
    }
}

pub(crate) async fn push_note(
    client: &HackmdClient,
    files: &LocalFiles,
    input: PushNoteInput,
) -> Result<Result<PushNoteOutput, NoteResolution>, PushNoteError> {
    files.allow(&input.local_path)?;
    // From reading the file and its record until the record is saved.
    let _sync = files.sync_lock().await;
    let local = validate_and_read_local(files, &input)?;
    let tracked = files.state().load_for_local_path(&input.local_path)?;
    let note = crate::note::reference::ResolvedNoteRef {
        workspace: tracked.state.workspace.clone(),
        note_id: tracked.state.internal_id.clone(),
    };

    // Without note_ref the record names the note. A team_path that agrees with
    // it is redundant but harmless, as it always was; one that names another
    // workspace means the caller has the wrong file or note in mind.
    if input.note_ref.is_none()
        && input
            .workspace
            .as_ref()
            .is_some_and(|workspace| !workspace.same_as(&note.workspace))
    {
        return Err(PushNoteError::TrackedWorkspaceMismatch);
    }
    if let Some(note_ref) = input.note_ref.as_deref() {
        // A bare note ID without team_path is read in the tracked note's own
        // workspace: the cross-check is about which note, and omitting
        // team_path should not make a team note look like a different one.
        let resolution = crate::note::reference::resolve_note_ref_from(
            client,
            input.workspace.clone(),
            note.workspace.clone(),
            note_ref,
            input.refresh,
        )
        .await?;
        let NoteResolution::Resolved { note: named } = resolution else {
            return Ok(Err(resolution));
        };
        if !named.same_as(&note) {
            return Err(PushNoteError::TrackingMismatch);
        }
    }
    let _writes = client.lock_note_writes(&note.note_id).await;
    let remote = client
        .get_note_snapshot(&note.workspace, &note.note_id)
        .await?;
    push_resolved(
        client,
        files,
        Guard {
            strategy: input.strategy,
            expected_remote_hash: input.expected_remote_hash.as_deref(),
        },
        tracked,
        note,
        remote,
        local,
    )
    .await
}

fn validate_and_read_local(
    files: &LocalFiles,
    input: &PushNoteInput,
) -> Result<String, PushNoteError> {
    if crate::hash::is_malformed(input.expected_remote_hash.as_deref()) {
        return Err(PushNoteError::MalformedExpectedHash);
    }
    if matches!(input.strategy, PushStrategy::Overwrite) {
        if !input.confirm {
            return Err(PushNoteError::OverwriteConfirmationRequired);
        }

        // An overwrite replaces whatever the remote holds, so a hash naming the
        // remote a merge was built against would guard nothing.
        if input.expected_remote_hash.is_some() {
            return Err(PushNoteError::OverwriteWithExpectedHash);
        }
    }
    Ok(read_local_body(
        files,
        &input.local_path,
        input.confirm_large_file,
    )?)
}

async fn push_resolved(
    client: &HackmdClient,
    files: &LocalFiles,
    guard: Guard<'_>,
    tracked: crate::sync::state::LoadedTrackedState,
    note: crate::note::reference::ResolvedNoteRef,
    snapshot: std::sync::Arc<Snapshot>,
    local: String,
) -> Result<Result<PushNoteOutput, NoteResolution>, PushNoteError> {
    // The remote body a push is judged against, and when it last changed.
    let remote = std::sync::Arc::clone(&snapshot.content);
    let title = snapshot.title.clone();
    let remote_timestamp = snapshot.last_changed_at;

    // Every result reports the tracked canonical path, not the caller's
    // spelling of it, and the conflict snapshot is written beside that path.
    let target = Target {
        workspace: &note.workspace,
        note_id: &note.note_id,
        local_path: &tracked.state.local_path,
        baseline_path: &tracked.baseline_path,
    };
    let write = if matches!(guard.strategy, PushStrategy::Safe) {
        // The remote digest is the snapshot's, computed once however often the
        // note is read.
        let remote_digest = snapshot.digest();
        let local_digest = crate::local::offload(|| body_digest(&local));
        let remote_hash = body_hash_from_digest(&remote_digest);

        // A merge names the remote it was built against. If the remote has
        // moved since, even back to the baseline, writing the merge would bring
        // back whatever that move removed.
        let merged_against_other_remote = guard
            .expected_remote_hash
            .is_some_and(|expected| expected != remote_hash);

        // Always judged against the recorded baseline first, so a remote-only
        // change is never mistaken for a local one, whatever hash is supplied.
        match classify_changes(&tracked.baseline_digest, &local_digest, &remote_digest) {
            ChangeState::InSync => {
                return Ok(Ok(synced(
                    &target,
                    PushStatus::NothingToPush,
                    tracked.state.baseline_body_hash.clone(),
                    remote_timestamp,
                    drift(&title, &local, || {
                        crate::note::body::body_title(&tracked.baseline_body)
                    }),
                )));
            }

            // Nothing to write, but the baseline moves to the converged body,
            // or the next check reports a conflict.
            ChangeState::Converged => false,

            // A merge built against exactly this remote body may replace it.
            // Anything newer on the remote is still a conflict below.
            ChangeState::Conflict if guard.expected_remote_hash == Some(remote_hash.as_str()) => {
                true
            }
            ChangeState::RemoteOnly => {
                return Ok(Ok(PushNoteOutput {
                    instructions: Some(REMOTE_CHANGED_INSTRUCTIONS.to_owned()),
                    ..output(&target, PushStatus::RemoteChanged)
                }));
            }
            ChangeState::LocalOnly if !merged_against_other_remote => true,
            ChangeState::Conflict | ChangeState::LocalOnly => {
                // The conflict is the result; a snapshot that cannot be saved
                // is reported beside it rather than replacing it with an error.
                let (snapshot_path, snapshot_error) =
                    match write_snapshot(files, tracked.state.clone(), &remote, &remote_hash) {
                        Ok(path) => (Some(path), None),
                        Err(error) => (None, Some(error.to_string())),
                    };
                return Ok(Ok(PushNoteOutput {
                    remote_body_hash: Some(remote_hash),
                    diff_summary: Some(conflict_diff(&tracked.baseline_body, &local, &remote)),
                    snapshot_path,
                    snapshot_error,
                    instructions: Some(CONFLICT_INSTRUCTIONS.to_owned()),
                    ..output(&target, PushStatus::Conflict)
                }));
            }
        }
    } else {
        remote.as_str() != local.as_str()
    };

    // Only the local body is needed from here on. Holding the remote and the
    // baseline through the write and its read-back would keep three copies of a
    // large note alive at once.
    drop(remote);
    drop(snapshot);
    // All that drift needs of the baseline, taken before it goes.
    let synced_title =
        crate::local::offload(|| crate::note::body::body_title(&tracked.baseline_body));
    drop(tracked.baseline_body);

    let (status, timestamp, title) = if write {
        let written = client
            .write_note_body(&note.workspace, &note.note_id, &local)
            .await?;
        // The read-back's title, which a rename made meanwhile has changed.
        (PushStatus::Pushed, written.last_changed_at, written.title)
    } else {
        (PushStatus::NothingToPush, remote_timestamp, title)
    };
    // Written or not, the baseline moves to the body both sides now hold.
    let hash =
        advance_state(files, tracked.state.clone(), &local, timestamp).map_err(|source| {
            if status == PushStatus::Pushed {
                PushNoteError::StatePersistenceAfterWrite {
                    note_id: note.note_id.clone(),
                    source: Box::new(source),
                }
            } else {
                source.into()
            }
        })?;
    Ok(Ok(synced(
        &target,
        status,
        hash,
        timestamp,
        drift(&title, &local, || synced_title),
    )))
}

/// The `title_drift` a push reports, worked out only where the remote ends up
/// holding the local body, and so only on those paths. `synced` gives the
/// title of the baseline.
fn drift(title: &str, local: &str, synced: impl FnOnce() -> Option<String>) -> Option<String> {
    crate::local::offload(|| crate::note::body::title_drift(title, local, synced))
}

/// What a push may overwrite: the strategy, and for a safe push the remote
/// body a merge was built from.
#[derive(Clone, Copy)]
struct Guard<'a> {
    strategy: PushStrategy,
    expected_remote_hash: Option<&'a str>,
}

/// The note and the two files every push result names, borrowed once so the
/// result builders do not repeat them.
struct Target<'a> {
    workspace: &'a Workspace,
    note_id: &'a str,
    local_path: &'a Path,
    baseline_path: &'a Path,
}

fn output(target: &Target<'_>, status: PushStatus) -> PushNoteOutput {
    PushNoteOutput {
        status,
        workspace: target.workspace.clone(),
        note_id: target.note_id.to_owned(),
        local_path: target.local_path.to_path_buf(),
        baseline_path: target.baseline_path.to_path_buf(),
        body_hash: None,
        remote_timestamp: None,
        remote_body_hash: None,
        diff_summary: None,
        snapshot_path: None,
        snapshot_error: None,
        instructions: None,
        title_drift: None,
    }
}

/// A result for a converged or just-written note: baseline, local, and remote
/// now hold the same body, so one hash and the new timestamp let the caller
/// confirm the sync without re-reading the note (saving an API request).
fn synced(
    target: &Target<'_>,
    status: PushStatus,
    body_hash: String,
    remote_timestamp: Option<i64>,
    title_drift: Option<String>,
) -> PushNoteOutput {
    PushNoteOutput {
        body_hash: Some(body_hash),
        remote_timestamp: Some(timestamp_text(remote_timestamp)),
        title_drift,
        ..output(target, status)
    }
}

pub(crate) const REMOTE_CHANGED_INSTRUCTIONS: &str = "Only the remote changed since the last sync; hackmd_pull_note with note_ref: note_id, team_path: this team_path, and overwrite_local: true brings the local file up to date.";

pub(crate) const CONFLICT_INSTRUCTIONS: &str = "Both sides changed since the last sync. Merge snapshot_path (the current remote body) into local_path, then push again with expected_remote_hash set to remote_body_hash; that push writes only if the remote has not changed again. If snapshot_error is set instead of snapshot_path, resolve what it names and push again. Do not use strategy: overwrite until the merge is reviewed.";

/// Saves the remote body as `<name>.remote.md` beside the working file, and
/// records its hash so the next conflict knows the file is its own. An
/// existing file is replaced only while it still has the recorded content: a
/// file the user wrote, or edited while merging, is never overwritten.
fn write_snapshot(
    files: &LocalFiles,
    mut state: TrackedNoteState,
    remote: &str,
    remote_hash: &str,
) -> Result<PathBuf, PushNoteError> {
    let snapshot_path = state.local_path.with_extension("remote.md");
    files.allow_write(&snapshot_path)?;
    // Replaced only while it is still the snapshot read here, or still absent.
    let expect = if files.entry(&snapshot_path)?.is_some() {
        let (existing, stamp) = files.read_stamped(&snapshot_path, BODY_MAX_BYTES + 1)?;

        // Compared in stored form, so an editor that only rewrote its line
        // endings has not made it someone else's file. Reject a capped prefix
        // first: normalization must not hide unread merge edits.
        let ours = crate::local::offload(|| {
            crate::sync::stored_text(existing).map(|text| body_hash(&text))
        });
        if ours.is_none() || ours != state.remote_snapshot_hash {
            return Err(PushNoteError::SnapshotNotOurs {
                path: snapshot_path,
            });
        }
        Expect::Stamp(stamp)
    } else {
        Expect::Absent
    };
    files.write_atomic(&snapshot_path, remote.as_bytes(), false, expect)?;
    state.remote_snapshot_hash = Some(remote_hash.to_owned());

    // A snapshot whose hash never reached the record would read as someone
    // else's file from the next conflict on, so it does not stay behind.
    if let Err(error) = files.state().update_sidecar(&state) {
        let _ = files.remove_file(&snapshot_path);
        return Err(error.into());
    }
    Ok(snapshot_path)
}

fn conflict_diff(baseline: &str, local: &str, remote: &str) -> String {
    const DIFF_BYTES: usize = 1_900;
    let baseline = bounded_diff_input(baseline);
    let local = bounded_diff_input(local);
    let remote = bounded_diff_input(remote);
    let local_diff = bounded_unified_diff(&baseline, &local, ("baseline", "local"), DIFF_BYTES);
    let remote_diff = bounded_unified_diff(&baseline, &remote, ("baseline", "remote"), DIFF_BYTES);
    format!("LOCAL CHANGES\n{local_diff}\nREMOTE CHANGES\n{remote_diff}")
}

/// A bounded unified diff from `before` to `after`, for a pull to report what
/// it changed in the file it replaced.
pub(super) fn change_diff(before: &str, after: &str) -> String {
    const DIFF_BYTES: usize = 3_800;
    let diff = bounded_unified_diff(
        &bounded_diff_input(before),
        &bounded_diff_input(after),
        ("local", "remote"),
        DIFF_BYTES,
    );
    if diff.is_empty() {
        // Both ends match, so every change lies in the part left out.
        return "[changes lie in the middle of a large body, outside the ends compared]".to_owned();
    }
    diff
}

fn bounded_diff_input(value: &str) -> Cow<'_, str> {
    // Each side can emit at most 1.9 KiB. Keeping 8 KiB from both ends gives
    // the formatter ample context while preventing `similar` from indexing
    // hundreds of KiB that can never reach the result.
    const MAX_INPUT_BYTES: usize = 16 * 1024;
    if value.len() <= MAX_INPUT_BYTES {
        return Cow::Borrowed(value);
    }

    let mut head_end = MAX_INPUT_BYTES / 2;
    while !value.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = value.len() - MAX_INPUT_BYTES / 2;
    while !value.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start - head_end;
    Cow::Owned(format!(
        "[… {omitted} bytes omitted from diff input …]\n{}\n{}",
        &value[..head_end],
        &value[tail_start..]
    ))
}

fn bounded_unified_diff(
    baseline: &str,
    changed: &str,
    (from, to): (&str, &str),
    limit: usize,
) -> String {
    let diff = TextDiff::from_lines(baseline, changed);
    let mut writer = BoundedWriter::new(limit);
    let _ = diff
        .unified_diff()
        .context_radius(2)
        .header(from, to)
        .to_writer(&mut writer);
    writer.finish()
}

struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit + "…".len()),
            limit,
            truncated: false,
        }
    }

    fn finish(mut self) -> String {
        if self.truncated {
            self.bytes.extend_from_slice("…".as_bytes());
        }

        // The formatter writes whole `str` pieces and the cut lands on a
        // character boundary, so this is valid UTF-8; lossy costs nothing and
        // leaves no panic behind if that ever changes.
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

impl std::io::Write for BoundedWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        let remaining = self.limit.saturating_sub(self.bytes.len());
        if buffer.len() <= remaining {
            self.bytes.extend_from_slice(buffer);
            return Ok(buffer.len());
        }

        let text = std::str::from_utf8(buffer).map_err(std::io::Error::other)?;
        let mut end = remaining.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes.extend_from_slice(&buffer[..end]);
        self.truncated = true;
        Ok(end)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn advance_state(
    files: &LocalFiles,
    state: TrackedNoteState,
    body: &str,
    remote_timestamp: Option<i64>,
) -> Result<String, StateError> {
    let state = crate::local::offload(|| state.advance(body, remote_timestamp))?;
    files.state().persist_from_sync(&state, body)?;
    Ok(state.baseline_body_hash)
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::{
        PushNoteError, PushNoteInput, PushStatus, PushStrategy, conflict_diff, push_note,
        push_resolved,
    };
    use crate::{
        client::{HackmdClient, HackmdError},
        config::Config,
        fixture::{Scenario, SequenceServer},
        models::Workspace,
        sync::BODY_MAX_BYTES,
    };

    fn input(path: &Path, strategy: PushStrategy, confirm: bool) -> PushNoteInput {
        PushNoteInput {
            local_path: path.to_path_buf(),
            note_ref: None,
            workspace: None,
            refresh: false,
            strategy,
            confirm,
            expected_remote_hash: None,
            confirm_large_file: false,
        }
    }

    #[tokio::test]
    async fn a_push_that_never_becomes_visible_is_an_error() {
        const BASELINE: &str = r#"{"id":"note-id","title":"Note","content":"baseline"}"#;
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        // Read, PATCH, then a read-back that keeps showing the old body.
        let fixture = crate::fixture::SequenceServer::spawn_repeating([
            (200, BASELINE),
            (202, ""),
            (200, BASELINE),
        ]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");

        assert!(matches!(
            push_note(
                &client,
                &files,
                input(&local_path, PushStrategy::Safe, false)
            )
            .await,
            Err(PushNoteError::Api(HackmdError::ReadbackMismatch { .. }))
        ));
        // The baseline must not advance to a body HackMD never confirmed.
        let loaded = files
            .state()
            .load_for_local_path(&local_path)
            .expect("state should still load");
        assert_eq!(loaded.baseline_body, "baseline");
    }

    #[tokio::test]
    async fn an_edit_made_during_a_push_sees_what_was_pushed() {
        const OLD: &str = r#"{"id":"note-id","title":"Note","content":"baseline"}"#;
        const NEW: &str = r#"{"id":"note-id","title":"Note","content":"local edit"}"#;
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        // The push's fetch, PATCH and read-back, then only the edit's fetch.
        let fixture =
            SequenceServer::spawn_repeating([(200, OLD), (202, ""), (200, NEW), (200, NEW)]);
        let client = fixture.client();
        let edit = crate::note::edit::EditNoteInput {
            workspace: None,
            note_ref: "note-id".to_owned(),
            refresh: false,
            patch: "*** Begin Patch\n*** Update File: notes/note-id.md\n@@\n-baseline\n+edited\n*** End Patch"
                .to_owned(),
            expected_hash: Some(crate::hash::body_hash("baseline")),
        };

        let (pushed, edited) = tokio::join!(
            push_note(
                &client,
                &files,
                input(&local_path, PushStrategy::Safe, false)
            ),
            crate::note::edit::edit_note(&client, edit),
        );
        assert!(pushed.is_ok());
        assert!(matches!(
            edited,
            Err(crate::note::edit::EditNoteError::BodyChanged(_))
        ));
    }

    #[tokio::test]
    async fn confirmed_remote_write_with_failed_state_persistence_is_recoverable() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let tracked = files
            .state()
            .load_for_local_path(&local_path)
            .expect("tracked state should load before sabotage");

        let state_root = directory.path().join("state");
        fs::remove_dir_all(&state_root).expect("state fixture should be removable");
        fs::write(&state_root, "blocks directory recreation")
            .expect("blocking state file should write");

        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new("PATCH", "/v1/notes/note-id", 202, ""),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"local edit","lastChangedAt":2}"#,
            ),
        ]);
        let result = push_resolved(
            &fixture.client(),
            &files,
            super::Guard {
                strategy: PushStrategy::Safe,
                expected_remote_hash: None,
            },
            tracked,
            crate::note::reference::ResolvedNoteRef {
                workspace: Workspace::Personal,
                note_id: "note-id".to_owned(),
            },
            std::sync::Arc::new(crate::client::Snapshot::new(
                "baseline".to_owned(),
                "Note".to_owned(),
                None,
                None,
            )),
            "local edit".to_owned(),
        )
        .await;

        assert!(matches!(
            result,
            Err(PushNoteError::StatePersistenceAfterWrite { note_id, .. })
                if note_id == "note-id"
        ));
        fixture.finish();
    }

    #[tokio::test]
    async fn failed_remote_write_does_not_advance_local_state() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let tracked = files
            .state()
            .load_for_local_path(&local_path)
            .expect("tracked state should load");
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "PATCH",
            "/v1/notes/note-id",
            400,
            r#"{"error":"rejected"}"#,
        )]);

        let result = push_resolved(
            &fixture.client_without_retry("fixture-token"),
            &files,
            super::Guard {
                strategy: PushStrategy::Safe,
                expected_remote_hash: None,
            },
            tracked,
            crate::note::reference::ResolvedNoteRef {
                workspace: Workspace::Personal,
                note_id: "note-id".to_owned(),
            },
            std::sync::Arc::new(crate::client::Snapshot::new(
                "baseline".to_owned(),
                "Note".to_owned(),
                None,
                None,
            )),
            "local edit".to_owned(),
        )
        .await;

        assert!(matches!(result, Err(PushNoteError::Api(_))));
        assert_eq!(
            files
                .state()
                .load_for_local_path(&local_path)
                .expect("unchanged state should load")
                .baseline_body,
            "baseline"
        );
        fixture.finish();
    }

    #[tokio::test]
    async fn a_crlf_file_is_pushed_in_the_form_hackmd_stores() {
        // HackMD reads `\r\n` back as `\n` (measured 2026-10-08), so sending
        // the file's own bytes could never be confirmed by the read-back.
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "# Renamed\r\n\r\nedit\r\n").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r##"{"id":"note-id","title":"Note","content":"# Note\n"}"##,
            ),
            Scenario::new("PATCH", "/v1/notes/note-id", 202, "")
                .expect_body("LF line endings", |body| {
                    body == r##"{"content":"# Renamed\n\nedit\n"}"##
                }),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r##"{"id":"note-id","title":"Note","content":"# Renamed\n\nedit\n"}"##,
            ),
        ]);
        // The synced body's H1 gave the listed title, so a new one is drift.
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "# Note\n");
        let output = push_note(
            &fixture.client(),
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("push should succeed")
        .expect("direct note should resolve");
        fixture.finish();
        assert_eq!(output.status, PushStatus::Pushed);
        // The listing keeps "Note"; HackMD never renames a note for its H1.
        assert_eq!(output.title_drift.as_deref(), Some("Renamed"));

        // The CRLF file now matches its baseline: a second push writes nothing.
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r##"{"id":"note-id","title":"Renamed","content":"# Renamed\n\nedit\n"}"##,
        )]);
        let output = push_note(
            &fixture.client(),
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("push should succeed")
        .expect("direct note should resolve");
        fixture.finish();
        assert_eq!(output.status, PushStatus::NothingToPush);
        assert_eq!(output.title_drift, None);
    }

    #[tokio::test]
    async fn drift_follows_a_rename_made_during_the_push() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "# Renamed\n").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Old","content":"baseline"}"#,
            ),
            Scenario::new("PATCH", "/v1/notes/note-id", 202, ""),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r##"{"id":"note-id","title":"Renamed","content":"# Renamed\n"}"##,
            ),
        ]);
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &fixture.client(),
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("push should succeed")
        .expect("direct note should resolve");
        fixture.finish();
        assert_eq!(output.status, PushStatus::Pushed);
        assert_eq!(output.title_drift, None, "the read-back already shows it");
    }

    #[tokio::test]
    async fn safe_push_patches_reads_back_and_advances_baseline() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");

        // One read, one PATCH, one read-back: the safe strategy compares
        // against the body it already fetched rather than fetching it twice.
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"baseline"}"#,
            ),
            Scenario::new("PATCH", "/v1/notes/note-id", 202, "")
                .expect_body("the complete local body", |body| {
                    body == r#"{"content":"local edit"}"#
                }),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"local edit","lastChangedAt":2}"#,
            ),
        ]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &client,
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("safe push should succeed")
        .expect("direct note should resolve");
        assert_eq!(output.status, PushStatus::Pushed);

        // The result carries the converged hash and the new timestamp, so a
        // caller confirms the sync without a follow-up read.
        assert_eq!(output.body_hash, Some(crate::hash::body_hash("local edit")));
        assert_eq!(output.remote_timestamp.as_deref(), Some("2"));
        fixture.finish();
        let loaded = files
            .state()
            .load_for_local_path(&local_path)
            .expect("advanced state should load");
        assert_eq!(loaded.baseline_body, "local edit");
        assert_eq!(loaded.state.last_observed_remote_timestamp, "2");
    }

    #[test]
    fn an_oversized_snapshot_preserves_unread_merge_edits() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local").expect("local fixture should write");
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let mut state = files
            .state()
            .load_for_local_path(&local_path)
            .expect("tracked state should load")
            .state;
        let snapshot = state.local_path.with_extension("remote.md");

        // The capped read ends exactly at a CRLF boundary. Normalizing that
        // prefix matches the recorded hash but hides the unread merge edits.
        let lines = (super::BODY_MAX_BYTES + 1) / 3;
        assert_eq!(lines * 3, super::BODY_MAX_BYTES + 1);
        state.remote_snapshot_hash = Some(crate::hash::body_hash(&"a\n".repeat(lines)));
        let existing = format!("{}merge edits\n", "a\r\n".repeat(lines));
        fs::write(&snapshot, &existing).expect("snapshot should write");
        let result = super::write_snapshot(
            &files,
            state,
            "new remote",
            &crate::hash::body_hash("new remote"),
        );
        assert!(
            matches!(result, Err(PushNoteError::SnapshotNotOurs { .. })),
            "{result:?}"
        );
        assert_eq!(
            fs::read_to_string(snapshot).expect("snapshot should read"),
            existing
        );
    }

    /// A snapshot an editor only resaved with CRLF line endings is still the
    /// one this tool wrote, so the next conflict may replace it.
    #[tokio::test]
    async fn a_snapshot_resaved_with_crlf_is_still_ours() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory
            .path()
            .canonicalize()
            .expect("temp directory should resolve")
            .join("note.md");
        let snapshot = local_path.with_extension("remote.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"remote\nedit\n"}"#,
            ),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"newer remote"}"#,
            ),
        ]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let push = || {
            push_note(
                &client,
                &files,
                input(&local_path, PushStrategy::Safe, false),
            )
        };

        let output = push()
            .await
            .expect("comparison should succeed")
            .expect("direct note should resolve");
        assert_eq!(output.snapshot_path.as_deref(), Some(snapshot.as_path()));
        fs::write(&snapshot, "remote\r\nedit\r\n").expect("snapshot should resave");

        let output = push()
            .await
            .expect("comparison should succeed")
            .expect("direct note should resolve");
        assert_eq!(output.snapshot_error, None);
        assert_eq!(
            fs::read_to_string(&snapshot).expect("snapshot should read"),
            "newer remote"
        );
        fixture.finish();
    }

    #[tokio::test]
    async fn safe_push_reports_conflict_without_patch() {
        const REMOTE: &str = r#"{"id":"note-id","title":"Note","content":"remote edit"}"#;
        const NEWER: &str = r#"{"id":"note-id","title":"Note","content":"newer remote"}"#;
        let directory = tempfile::tempdir().expect("temp directory should create");
        // Canonical, as the record keeps it and the results report it.
        let local_path = directory
            .path()
            .canonicalize()
            .expect("temp directory should resolve")
            .join("note.md");
        let snapshot = local_path.with_extension("remote.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        fs::write(&snapshot, "user notes").expect("unrelated file should write");
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new("GET", "/v1/notes/note-id", 200, REMOTE),
            Scenario::new("GET", "/v1/notes/note-id", 200, REMOTE),
            Scenario::new("GET", "/v1/notes/note-id", 200, NEWER),
        ]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let push = || {
            push_note(
                &client,
                &files,
                input(&local_path, PushStrategy::Safe, false),
            )
        };

        // A file this tool did not write is left alone, and the conflict is
        // still reported in full.
        let output = push()
            .await
            .expect("comparison should succeed")
            .expect("direct note should resolve");
        assert_eq!(output.status, PushStatus::Conflict);

        // A conflict reports remote_body_hash, not the converged fields: being
        // None, they are omitted from the serialized result.
        assert!(output.body_hash.is_none());
        assert!(output.remote_timestamp.is_none());
        assert!(output.remote_body_hash.is_some());
        assert!(
            output
                .baseline_path
                .ends_with("personal--note%2Did.baseline.md")
        );
        assert_eq!(output.local_path, local_path);
        assert!(output.snapshot_path.is_none());
        assert!(output.snapshot_error.is_some());
        assert_eq!(
            fs::read_to_string(&snapshot).expect("user file should read"),
            "user notes"
        );
        let diff = output.diff_summary.expect("diff summary should exist");
        assert!(diff.contains("LOCAL CHANGES"));
        assert!(diff.contains("REMOTE CHANGES"));

        // Once it is gone, the conflict writes its own snapshot, and a later
        // conflict may replace that one.
        fs::remove_file(&snapshot).expect("user file should remove");
        for expected in ["remote edit", "newer remote"] {
            let output = push()
                .await
                .expect("comparison should succeed")
                .expect("direct note should resolve");
            assert_eq!(
                output.snapshot_path.as_deref(),
                Some(snapshot.as_path()),
                "{:?}",
                output.snapshot_error
            );
            assert_eq!(
                fs::read_to_string(&snapshot).expect("snapshot should read"),
                expected
            );
        }
        assert_eq!(
            fs::read_to_string(&local_path).expect("local should read"),
            "local edit"
        );
        fixture.finish();
    }

    #[tokio::test]
    async fn a_merged_push_writes_only_against_the_remote_it_merged() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"remote edit"}"#,
            ),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"remote edit"}"#,
            ),
            Scenario::new("PATCH", "/v1/notes/note-id", 202, "")
                .expect_body("the merged body", |body| body == r#"{"content":"merged"}"#),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"merged","lastChangedAt":4}"#,
            ),
        ]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");

        let conflict = push_note(
            &client,
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("comparison should succeed")
        .expect("tracked note should resolve");
        assert_eq!(conflict.status, PushStatus::Conflict);
        let remote_hash = conflict.remote_body_hash.expect("conflict reports a hash");

        fs::write(&local_path, "merged").expect("merge should write");
        let mut merged = input(&local_path, PushStrategy::Safe, false);
        merged.expected_remote_hash = Some(remote_hash);
        let pushed = push_note(&client, &files, merged)
            .await
            .expect("merged push should succeed")
            .expect("tracked note should resolve");
        assert_eq!(pushed.status, PushStatus::Pushed);
        assert_eq!(
            files
                .state()
                .load_for_local_path(&local_path)
                .expect("advanced state should load")
                .baseline_body,
            "merged"
        );
        fixture.finish();
    }

    #[tokio::test]
    async fn a_supplied_hash_never_turns_a_remote_change_into_a_push() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "baseline").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"remote edit"}"#,
        )]);
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let mut stale = input(&local_path, PushStrategy::Safe, false);
        stale.expected_remote_hash = Some(crate::hash::body_hash("remote edit"));

        let output = push_note(&fixture.client(), &files, stale)
            .await
            .expect("comparison should succeed")
            .expect("tracked note should resolve");

        // Only the one GET: the unchanged local file must never be written over
        // someone else's remote edit.
        assert_eq!(output.status, PushStatus::RemoteChanged);
        assert_eq!(fixture.finish().len(), 1);
    }

    #[tokio::test]
    async fn a_malformed_expected_hash_is_refused_before_any_request() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "merged").expect("local fixture should write");
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let client = HackmdClient::new(Config::for_tests()).expect("client should build");
        let mut merged = input(&local_path, PushStrategy::Safe, false);
        merged.expected_remote_hash = Some("not-a-hash".to_owned());
        assert!(matches!(
            push_note(&client, &files, merged).await,
            Err(PushNoteError::MalformedExpectedHash)
        ));
    }

    #[tokio::test]
    async fn a_merge_is_not_pushed_once_the_remote_it_merged_has_moved() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "baseline plus merged remote edit")
            .expect("local fixture should write");

        // The remote edit that was merged has since been reverted, so the
        // remote is back at the baseline and the file looks locally changed.
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"baseline"}"#,
        )]);
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let mut merged = input(&local_path, PushStrategy::Safe, false);
        merged.expected_remote_hash = Some(crate::hash::body_hash("remote edit"));

        let output = push_note(&fixture.client(), &files, merged)
            .await
            .expect("comparison should succeed")
            .expect("tracked note should resolve");

        assert_eq!(output.status, PushStatus::Conflict);
        assert_eq!(
            output.remote_body_hash,
            Some(crate::hash::body_hash("baseline"))
        );
        assert_eq!(fixture.finish().len(), 1, "nothing may be written");
    }

    #[tokio::test]
    async fn identical_edits_on_both_sides_advance_the_baseline() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "same edit").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"same edit","lastChangedAt":5}"#,
        )]);
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &fixture.client(),
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("comparison should succeed")
        .expect("tracked note should resolve");
        assert_eq!(output.status, PushStatus::NothingToPush);
        assert_eq!(output.body_hash, Some(crate::hash::body_hash("same edit")));
        assert_eq!(output.remote_timestamp.as_deref(), Some("5"));
        assert_eq!(
            files
                .state()
                .load_for_local_path(&local_path)
                .expect("advanced state should load")
                .baseline_body,
            "same edit"
        );
        fixture.finish();
    }

    #[test]
    fn a_change_outside_the_compared_ends_is_still_reported() {
        let before = format!("{}middle-a{}", "x".repeat(20_000), "y".repeat(20_000));
        let after = format!("{}middle-b{}", "x".repeat(20_000), "y".repeat(20_000));
        assert!(super::change_diff(&before, &after).contains("middle of a large body"));
    }

    #[test]
    fn conflict_diff_is_bounded() {
        let baseline = "base\n".repeat(2_000);
        let local = "local\n".repeat(2_000);
        let remote = "remote\n".repeat(2_000);
        let summary = conflict_diff(&baseline, &local, &remote);
        assert!(summary.chars().count() <= 4_001);
        assert!(summary.ends_with('…'));
    }

    #[test]
    fn conflict_diff_bounds_maximum_size_single_lines_before_formatting() {
        let baseline = "a".repeat(BODY_MAX_BYTES);
        let local = "b".repeat(BODY_MAX_BYTES);
        let remote = "界".repeat(BODY_MAX_BYTES / "界".len());

        let summary = conflict_diff(&baseline, &local, &remote);

        assert!(summary.chars().count() <= 4_001);
        assert!(summary.contains("LOCAL CHANGES"));
        assert!(summary.contains("REMOTE CHANGES"));
        assert!(summary.contains("bytes omitted from diff input"));
        assert!(summary.ends_with('…'));
    }

    #[tokio::test]
    async fn unchanged_local_reports_remote_change_without_patch() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "baseline").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"remote edit"}"#,
        )]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &client,
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("comparison should succeed")
        .expect("direct note should resolve");
        assert_eq!(output.status, PushStatus::RemoteChanged);
        fixture.finish();
    }

    #[tokio::test]
    async fn unchanged_local_and_remote_is_a_no_op() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "baseline").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"baseline"}"#,
        )]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &client,
            &files,
            input(&local_path, PushStrategy::Safe, false),
        )
        .await
        .expect("comparison should succeed")
        .expect("direct note should resolve");
        assert_eq!(output.status, PushStatus::NothingToPush);
        // A no-op still reports the shared hash so the caller can confirm.
        assert_eq!(output.body_hash, Some(crate::hash::body_hash("baseline")));
        // The GET omitted lastChangedAt, so the timestamp is reported empty.
        assert_eq!(output.remote_timestamp.as_deref(), Some(""));
        fixture.finish();
    }

    /// A file that is not UTF-8 text, or not a file at all, is refused
    /// before any record is read or request made.
    #[tokio::test]
    async fn a_body_that_is_not_text_or_not_a_file_is_refused_before_network() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let client = HackmdClient::new(Config::for_tests()).expect("client should build");
        let files = crate::fixture::unconfined_files(directory.path().join("state"));

        let binary = directory.path().join("binary.md");
        fs::write(&binary, [0xff, 0xfe, 0x00]).expect("binary fixture should write");
        assert!(matches!(
            push_note(&client, &files, input(&binary, PushStrategy::Safe, false)).await,
            Err(PushNoteError::LocalBody(
                crate::sync::LocalBodyError::NotUtf8
            ))
        ));

        let folder = directory.path().join("folder.md");
        fs::create_dir(&folder).expect("directory fixture should create");
        assert!(matches!(
            push_note(&client, &files, input(&folder, PushStrategy::Safe, false)).await,
            Err(PushNoteError::LocalBody(
                crate::sync::LocalBodyError::NotAFile
            ))
        ));
    }

    #[tokio::test]
    async fn overwrite_requires_confirmation_before_network() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local").expect("local fixture should write");
        let client = HackmdClient::new(Config::for_tests()).expect("client should build");
        let files = crate::fixture::unconfined_files(directory.path().join("state"));
        assert!(matches!(
            push_note(
                &client,
                &files,
                input(&local_path, PushStrategy::Overwrite, false)
            )
            .await,
            Err(PushNoteError::OverwriteConfirmationRequired)
        ));

        // A merge hash with an overwrite would guard nothing.
        let mut with_hash = input(&local_path, PushStrategy::Overwrite, true);
        with_hash.expected_remote_hash = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(matches!(
            push_note(&client, &files, with_hash).await,
            Err(PushNoteError::OverwriteWithExpectedHash)
        ));
    }

    #[tokio::test]
    async fn a_team_path_without_note_ref_is_refused_only_when_it_disagrees() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local").expect("local fixture should write");
        let client = HackmdClient::new(Config::for_tests()).expect("client should build");
        let team = |team_path: &str| Workspace::Team {
            team_path: team_path.to_owned(),
        };
        let pushing = |workspace, refresh| PushNoteInput {
            workspace,
            refresh,
            ..input(&local_path, PushStrategy::Safe, false)
        };
        // A stray team on a personal note, and another team on a team note.
        for (tracked, stray) in [(Workspace::Personal, "core"), (team("core"), "other")] {
            let state = tempfile::tempdir().expect("temp directory should create");
            let files = crate::fixture::tracked_files_in(
                tracked,
                state.path(),
                "note-id",
                &local_path,
                "baseline",
            );
            assert!(matches!(
                push_note(&client, &files, pushing(Some(team(stray)), false)).await,
                Err(PushNoteError::TrackedWorkspaceMismatch)
            ));
        }

        let files = crate::fixture::tracked_files_in(
            team("core"),
            directory.path(),
            "note-id",
            &local_path,
            "baseline",
        );

        // The record's own team, in any case as HackMD reads it, and an unused
        // refresh go through, as they did before the check existed: they get as
        // far as the network. So does a bare ID cross-checked in that team.
        for (workspace, refresh) in [
            (Some(team("core")), false),
            (Some(team("CORE")), false),
            (None, true),
        ] {
            assert!(matches!(
                push_note(&client, &files, pushing(workspace, refresh)).await,
                Err(PushNoteError::Api(_))
            ));
        }
        let cross_checked = PushNoteInput {
            note_ref: Some("note-id".to_owned()),
            ..pushing(Some(team("CORE")), false)
        };
        assert!(matches!(
            push_note(&client, &files, cross_checked).await,
            Err(PushNoteError::Api(_))
        ));
    }

    #[tokio::test]
    async fn confirmed_overwrite_patches_and_reads_back() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "forced local").expect("local fixture should write");
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"remote edit"}"#,
            ),
            Scenario::new("PATCH", "/v1/notes/note-id", 202, ""),
            Scenario::new(
                "GET",
                "/v1/notes/note-id",
                200,
                r#"{"id":"note-id","title":"Note","content":"forced local","lastChangedAt":3}"#,
            ),
        ]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &client,
            &files,
            input(&local_path, PushStrategy::Overwrite, true),
        )
        .await
        .expect("overwrite should succeed")
        .expect("direct note should resolve");
        assert_eq!(output.status, PushStatus::Pushed);
        assert_eq!(
            output.body_hash,
            Some(crate::hash::body_hash("forced local"))
        );
        assert_eq!(output.remote_timestamp.as_deref(), Some("3"));
        fixture.finish();
    }

    #[tokio::test]
    async fn overwrite_matching_remote_writes_nothing_and_reports_the_hash() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "same body").expect("local fixture should write");
        // Only the GET is scripted: a PATCH would find no scenario.
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"same body","lastChangedAt":7}"#,
        )]);
        let client = fixture.client();
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let output = push_note(
            &client,
            &files,
            input(&local_path, PushStrategy::Overwrite, true),
        )
        .await
        .expect("overwrite should succeed")
        .expect("direct note should resolve");
        assert_eq!(output.status, PushStatus::NothingToPush);
        assert_eq!(output.body_hash, Some(crate::hash::body_hash("same body")));
        assert_eq!(output.remote_timestamp.as_deref(), Some("7"));
        fixture.finish();
        let loaded = files
            .state()
            .load_for_local_path(&local_path)
            .expect("advanced state should load");
        assert_eq!(loaded.baseline_body, "same body");
    }

    #[tokio::test]
    async fn a_bare_note_id_is_checked_in_the_tracked_workspace() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "baseline").expect("local fixture should write");
        let files = crate::fixture::tracked_files_in(
            Workspace::Team {
                team_path: "core".to_owned(),
            },
            directory.path(),
            "note-id",
            &local_path,
            "baseline",
        );
        let fixture = SequenceServer::spawn_scenarios([Scenario::new(
            "GET",
            "/v1/teams/core/notes/note-id",
            200,
            r#"{"id":"note-id","title":"Note","content":"baseline"}"#,
        )]);
        let mut named = input(&local_path, PushStrategy::Safe, false);
        named.note_ref = Some("note-id".to_owned());

        let output = push_note(&fixture.client(), &files, named)
            .await
            .expect("a matching bare ID should pass the cross-check")
            .expect("tracked note should resolve");
        assert_eq!(output.status, PushStatus::NothingToPush);
        fixture.finish();
    }

    #[tokio::test]
    async fn a_note_ref_naming_another_note_is_refused() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "local edit").expect("local fixture should write");
        let client = HackmdClient::new(Config::for_tests()).expect("client should build");
        let files =
            crate::fixture::tracked_files(directory.path(), "note-id", &local_path, "baseline");
        let mut other = input(&local_path, PushStrategy::Safe, false);
        other.note_ref = Some("other-id".to_owned());
        assert!(matches!(
            push_note(&client, &files, other).await,
            Err(PushNoteError::TrackingMismatch)
        ));
    }

    #[tokio::test]
    async fn a_short_link_to_another_workspaces_note_is_refused() {
        let directory = tempfile::tempdir().expect("temp directory should create");
        let local_path = directory.path().join("note.md");
        fs::write(&local_path, "baseline").expect("local fixture should write");
        let files = crate::fixture::tracked_files_in(
            Workspace::Team {
                team_path: "core".to_owned(),
            },
            directory.path(),
            "note-id",
            &local_path,
            "baseline",
        );

        // The link names no workspace, so every one is searched rather than
        // only the tracked team, and the personal note it names is reported.
        let fixture = SequenceServer::spawn_scenarios([
            Scenario::new(
                "GET",
                "/v1/teams",
                200,
                r#"[{"id":"t","name":"Core","path":"core"}]"#,
            ),
            Scenario::new(
                "GET",
                "/v1/notes",
                200,
                r#"[{"id":"mine","title":"Mine","shortId":"SkE33UTHf"}]"#,
            ),
            Scenario::new(
                "GET",
                "/v1/teams/core/notes",
                200,
                r#"[{"id":"note-id","title":"Note","shortId":"other"}]"#,
            ),
        ]);
        let mut named = input(&local_path, PushStrategy::Safe, false);
        named.note_ref = Some("https://hackmd.io/s/SkE33UTHf".to_owned());
        assert!(matches!(
            push_note(&fixture.client(), &files, named).await,
            Err(PushNoteError::TrackingMismatch)
        ));
        fixture.finish();
    }
}
