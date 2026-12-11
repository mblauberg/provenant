//! Content-addressed graph text beside the checkpoint.
//!
//! A saved checkpoint carries an envelope-owned map of text references. The
//! bytes live in `graph-<id>.prompt-<hex>` files in the graph directory, so graph
//! size does not grow with brief size times node count. Inline prompts remain valid.
use super::*;
use serde_json::Value;
use std::borrow::Cow;

fn prefix(id: &str) -> String {
    format!("graph-{id}.prompt-")
}

// The envelope owns this map, outside user documents and parameters. JSON
// pointers identify only the strings we replaced, so user keys such as
// `brief_digest` remain ordinary data.
const STORED_TEXT: &str = "stored_text";

fn text_paths(value: &Value, path: &str, found: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let path = format!("{path}/{escaped}");
                if value.as_str().is_some_and(|text| {
                    !text.is_empty()
                        && matches!(
                            key.as_str(),
                            "prompt"
                                | "brief"
                                | "spec"
                                | "fragment"
                                | "excerpt"
                                | "_artifact_findings"
                                | "full_artifact_findings"
                                | "full_disposition_findings"
                        )
                }) {
                    found.push(path);
                } else {
                    text_paths(value, &path, found);
                }
            }
        }
        // Apply the large-text rule to scalars in objects and arrays alike.
        Value::String(text) if text.len() > 4096 => found.push(path.to_owned()),
        Value::Array(array) => {
            for (index, value) in array.iter().enumerate() {
                text_paths(value, &format!("{path}/{index}"), found);
            }
        }
        _ => {}
    }
}

/// Canonical size after text becomes fixed-width references, without I/O.
pub(super) fn compacted_len<T: serde::Serialize>(value: &T) -> usize {
    let Ok(mut value) = serde_json::to_value(value) else {
        return usize::MAX;
    };
    let mut paths = Vec::new();
    text_paths(&value, "", &mut paths);
    let mut references = serde_json::Map::new();
    for path in paths {
        let Some(text) = value.pointer_mut(&path) else {
            return usize::MAX;
        };
        *text = Value::Null;
        references.insert(path, Value::String("f".repeat(64)));
    }
    // The longest enclosing pointer is the immutable execution document;
    // checkpoint pointers use the shorter `/checkpoint` prefix. Both prefixes
    // contain only ASCII characters that canonical JSON leaves unescaped.
    let prefix_reserve = references.len().saturating_mul("/execution/document".len());
    if !references.is_empty() {
        let Some(object) = value.as_object_mut() else {
            return usize::MAX;
        };
        object.insert(STORED_TEXT.into(), Value::Object(references));
    }
    // The actual envelope prefixes these local pointers with execution or
    // checkpoint paths. Reserve their escaped canonical bytes too.
    canonical_len(&value).saturating_add(prefix_reserve)
}

/// Move normalised graph text into durable blobs without changing its bytes.
/// Blobs are durable before the checkpoint that names them is published.
pub(super) fn externalise(
    directory: &Directory,
    id: &str,
    value: &mut Value,
) -> Result<(), JournalError> {
    let mut wrote = false;
    let mut paths = Vec::new();
    text_paths(value, "", &mut paths);
    let mut references = serde_json::Map::new();
    for path in paths {
        let text = value.pointer_mut(&path).ok_or(JournalError::BadEnvelope)?;
        let prompt = text.as_str().ok_or(JournalError::BadEnvelope)?;
        let digest = provenant_core::hex(CanonicalV1::file_digest(prompt.as_bytes()).bytes());
        let name: OsString = format!("{}{digest}", prefix(id)).into();
        if directory.metadata_at(&name, false).is_err() {
            directory
                .atomic_write(
                    &name,
                    ".graph-prompt.",
                    prompt.as_bytes(),
                    PublishMode::Replace,
                )?
                .require_durable()
                .map_err(JournalError::DurabilityUnconfirmed)?;
            wrote = true;
        }
        *text = Value::Null;
        references.insert(path, Value::String(digest));
    }
    if !references.is_empty() {
        let root = value.as_object_mut().ok_or(JournalError::BadEnvelope)?;
        if root.contains_key(STORED_TEXT) {
            return Err(JournalError::BadEnvelope);
        }
        root.insert(STORED_TEXT.into(), Value::Object(references));
    }
    if wrote {
        directory
            .sync()
            .map_err(JournalError::DurabilityUnconfirmed)?;
    }
    Ok(())
}

/// Restore inline prompts from the store. Bytes without digests are returned
/// untouched.
pub(super) fn rehydrate<'a>(
    directory: &Directory,
    id: &str,
    bytes: &'a [u8],
) -> Result<Cow<'a, [u8]>, JournalError> {
    let marker = b"\"stored_text\"";
    if !bytes.windows(marker.len()).any(|window| window == marker) {
        return Ok(Cow::Borrowed(bytes));
    }
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| JournalError::BadEnvelope)?;
    rehydrate_value(directory, id, &mut value)?;
    serde_json::to_vec(&value)
        .map(Cow::Owned)
        .map_err(|_| JournalError::BadEnvelope)
}

/// Copy and verify every prompt blob for a graph into its retirement archive.
/// The caller holds the graph journal lock for the whole operation.
pub(super) fn archive(
    directory: &Directory,
    archive: &Directory,
    id: &str,
) -> Result<(), JournalError> {
    let prefix = prefix(id);
    for entry in directory.entries()? {
        let name = entry?;
        let Some(digest) = name.to_str().and_then(|name| name.strip_prefix(&prefix)) else {
            continue;
        };
        if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let text = read_text(directory, id, digest)?;
        archive
            .atomic_write(
                &name,
                ".graph-retired-prompt.",
                text.as_bytes(),
                PublishMode::NoReplace,
            )?
            .require_durable()
            .map_err(JournalError::DurabilityUnconfirmed)?;
    }
    archive.sync().map_err(JournalError::DurabilityUnconfirmed)
}

/// Remove a graph's prompt blobs after their archive copy is durable.
pub(super) fn remove(directory: &Directory, id: &str) -> Result<(), JournalError> {
    let prefix = prefix(id);
    let mut removed = false;
    for entry in directory.entries()? {
        let name = entry?;
        if name.to_str().is_some_and(|name| {
            name.strip_prefix(&prefix).is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        }) {
            match directory.unlink(&name) {
                Ok(()) => removed = true,
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    if removed {
        directory
            .sync()
            .map_err(JournalError::DurabilityUnconfirmed)?;
    }
    Ok(())
}

/// Restore and verify references in an already parsed checkpoint.
pub(super) fn rehydrate_value(
    directory: &Directory,
    id: &str,
    value: &mut Value,
) -> Result<(), JournalError> {
    if let Some(references) = value
        .as_object_mut()
        .and_then(|root| root.remove(STORED_TEXT))
    {
        let references = references.as_object().ok_or(JournalError::BadEnvelope)?;
        for (path, digest) in references {
            let text = value.pointer_mut(path).ok_or(JournalError::BadEnvelope)?;
            if !text.is_null() {
                return Err(JournalError::BadEnvelope);
            }
            *text = Value::String(read_text(
                directory,
                id,
                digest.as_str().ok_or(JournalError::BadEnvelope)?,
            )?);
        }
    }
    Ok(())
}

fn read_text(directory: &Directory, id: &str, digest: &str) -> Result<String, JournalError> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(JournalError::BadEnvelope);
    }
    let name: OsString = format!("{}{digest}", prefix(id)).into();
    let prompt = directory
        .read_stable(&name, MAX_CHECKPOINT_BYTES)
        .map_err(|error| {
            if error.is_not_found() {
                JournalError::BadEnvelope
            } else if matches!(error, FsError::TooLarge { .. }) {
                JournalError::TooLarge
            } else {
                error.into()
            }
        })?;
    if provenant_core::hex(CanonicalV1::file_digest(&prompt).bytes()) != digest {
        return Err(JournalError::BadDigest);
    }
    String::from_utf8(prompt).map_err(|_| JournalError::BadEnvelope)
}

/// Remove prompt blobs incrementally so a caller's sweep budget also bounds
/// enumeration and each unlink. An interrupted pass is safely retried: blobs
/// already removed are absent on the next directory stream.
pub(super) struct PromptCollection {
    pub removed: bool,
    pub interrupted_at: Option<std::path::PathBuf>,
    pub continuation: Option<provenant_os::fs::DirectoryPosition>,
}

pub(super) fn collect(
    directory: &Directory,
    id: &str,
    control: &provenant_core::SweepControl<'_>,
    resume: Option<provenant_os::fs::DirectoryPosition>,
) -> Result<PromptCollection, JournalError> {
    let prefix = prefix(id);
    let mut report = PromptCollection {
        removed: false,
        interrupted_at: None,
        continuation: None,
    };
    let mut entries = directory.entries()?;
    if let Some(position) = resume
        && entries.seek(position).is_err()
    {
        entries = directory.entries()?;
    }
    loop {
        let before = entries.position()?;
        let Some(entry) = entries.next() else { break };
        let name = entry?;
        let path = directory.anchored_path().join(&name);
        if !control.should_continue() {
            if report.removed {
                directory
                    .sync()
                    .map_err(JournalError::DurabilityUnconfirmed)?;
            }
            report.interrupted_at = Some(path);
            report.continuation = Some(before);
            return Ok(report);
        }
        if name.to_str().is_some_and(|name| {
            name.strip_prefix(&prefix).is_some_and(|rest| {
                rest.len() == 64 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        }) {
            if !control.should_continue() {
                if report.removed {
                    directory
                        .sync()
                        .map_err(JournalError::DurabilityUnconfirmed)?;
                }
                report.interrupted_at = Some(path);
                report.continuation = Some(before);
                return Ok(report);
            }
            match directory.unlink(&name) {
                Ok(()) => report.removed = true,
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_prompts_preserve_raw_bytes_and_digest() {
        let temp = tempfile::tempdir().unwrap();
        let directory = Directory::open_anchor(temp.path()).unwrap();
        let secret = "AKIAIOSFODNN7EXAMPLE";
        let _scope = provenant_redact::publication_scope([secret.as_bytes().to_vec()]).unwrap();
        let mut value = json!({"execution": {"document": {"nodes": [
            {"id": "a", "prompt": format!("deploy with {secret} now")}
        ]}}});
        value = prompt_text::normalise(&value, prompt_text::Context::Document).unwrap();
        externalise(&directory, "g", &mut value).unwrap();
        let digest = value[STORED_TEXT]["/execution/document/nodes/0/prompt"]
            .as_str()
            .unwrap()
            .to_owned();
        let stored = directory
            .read_stable(&OsString::from(format!("{}{digest}", prefix("g"))), 1 << 20)
            .unwrap();
        let stored = String::from_utf8(stored).unwrap();
        assert_eq!(stored, format!("deploy with {secret} now"));
        assert_eq!(
            provenant_core::hex(CanonicalV1::file_digest(stored.as_bytes()).bytes()),
            digest
        );
        let persisted = serde_json::to_vec(&value).unwrap();
        let restored = rehydrate(&directory, "g", &persisted).unwrap();
        let restored: Value = serde_json::from_slice(&restored).unwrap();
        assert_eq!(
            restored["execution"]["document"]["nodes"][0]["prompt"],
            stored
        );
    }

    #[test]
    fn submission_snapshots_and_composite_briefs_share_one_blob() {
        let temp = tempfile::tempdir().unwrap();
        let directory = Directory::open_anchor(temp.path()).unwrap();
        let brief = "work ".repeat(200_000);
        let original = json!({"execution":{"document":{
            "nodes":[{"id":"work","composite":{"nodes":[{"id":"child","prompt":brief}]}}],
            "provenance":{"parameters":{"brief":brief,"brief_digest":"user field","prompt_digest":"another user field","spec":brief}},
            "template_resolvers":{"brief":[brief]},
            "submission_patch":{"nodes":[{"id":"work","with":{"brief":brief},
                "composite":{"nodes":[{"id":"child","prompt":brief}]}}]}
        }},"checkpoint":{"expansions":[{"patterns":[{"parameters":{"brief":brief}}]}]}});
        let mut stored = original.clone();
        externalise(&directory, "snapshots", &mut stored).unwrap();
        let bytes = serde_json::to_vec(&stored).unwrap();
        assert!(bytes.len() < 4_096);
        assert_eq!(directory.entries().unwrap().count(), 1);
        let restored = rehydrate(&directory, "snapshots", &bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&restored).unwrap(),
            original
        );
    }

    #[test]
    fn small_pending_fragments_are_stored_by_reference_and_reload() {
        let temp = tempfile::tempdir().unwrap();
        let directory = Directory::open_anchor(temp.path()).unwrap();
        let original = json!({"checkpoint":{"nodes":[{
            "id":"agent", "fragment":"{\"schema_version\":1,\"nodes\":[]}",
            "outputs":{"result":{"excerpt":"A short final result", "digest":"sha256:unchanged"}}
        }]}});
        let mut stored = original.clone();
        externalise(&directory, "fragment", &mut stored).unwrap();
        assert!(stored["checkpoint"]["nodes"][0]["fragment"].is_null());
        assert!(stored["checkpoint"]["nodes"][0]["outputs"]["result"]["excerpt"].is_null());
        assert_eq!(
            stored[STORED_TEXT]["/checkpoint/nodes/0/outputs/result/excerpt"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        assert_eq!(
            stored[STORED_TEXT]["/checkpoint/nodes/0/fragment"]
                .as_str()
                .unwrap()
                .len(),
            64
        );
        let persisted = serde_json::to_vec(&stored).unwrap();
        let restored = rehydrate(&directory, "fragment", &persisted).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&restored).unwrap(),
            original
        );
    }
}
