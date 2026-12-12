//! Advisory warnings for port declarations placed in the wrong file.
use super::{Layer, MAX_PORTS_BYTES, PORTS_CONFIG, PortTable, project_key_for};
use std::{fs, io::Read, path::Path};

/// Every dotted leaf of a port table, derived from the compiled declaration so
/// a new port key is covered without editing this list. Synthetic `source`
/// labels and `schema_version` are not configuration leaves.
pub(crate) fn port_leaf_paths(value: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map {
                if key == "schema_version" || (key == "source" && !prefix.contains('.')) {
                    continue;
                }
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                port_leaf_paths(child, &path, out);
            }
        }
        _ => {
            if !prefix.is_empty() {
                out.push(prefix.to_owned());
            }
        }
    }
}

/// Read at most `MAX_PORTS_BYTES` from a path, mirroring the port layer
/// reader's bound. Missing, unreadable and oversized files are treated as
/// absent so an advisory warning never has to read an unbounded file.
fn read_bounded(path: &Path) -> Option<Vec<u8>> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_PORTS_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_PORTS_BYTES).then_some(bytes)
}

/// Whether a dotted port-leaf path is present in a parsed TOML document. Both
/// implicit tables and inline tables are followed, and numeric segments are
/// valid keys: `verify.tiers` is keyed `"0".."3"`.
fn toml_has_path(table: &toml_edit::Table, dotted: &str) -> bool {
    let parts: Vec<&str> = dotted.split('.').collect();
    let Some((first, rest)) = parts.split_first() else {
        return false;
    };
    table
        .get(first)
        .is_some_and(|item| toml_item_has_path(item, rest))
}

/// Continue a `toml_has_path` walk from a `toml_edit::Item`. `as_table_like`
/// covers ordinary tables, implicit dotted-key tables and inline tables; a
/// value at the final segment is itself a present leaf.
fn toml_item_has_path(item: &toml_edit::Item, rest: &[&str]) -> bool {
    let Some((part, tail)) = rest.split_first() else {
        return item.is_value() || item.as_table_like().is_some();
    };
    item.as_table_like()
        .and_then(|table| table.get(part))
        .is_some_and(|child| toml_item_has_path(child, tail))
}

/// Advisory warnings for port declarations an operator placed where no port
/// reader will ever see them. A port table in `config.toml`, or a host-project
/// layer filed under the obsolete 64-digit target-seed key rather than the
/// ProjectId binding directory, is silently ignored today. Both cases warn and
/// name the file and the key; neither refuses the command that asked for the check.
pub fn port_declaration_warnings(project: Option<&Path>, host_state: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let Some(project) = project else {
        return warnings;
    };

    let layers = crate::read_config_layers(host_state, Some(project));
    if let Some(layer) = layers
        .layers()
        .iter()
        .find(|layer| layer.source.layer == Layer::Project)
    {
        let config_path = &layer.path;
        let table = serde_json::to_value(PortTable::builtin()).unwrap_or_default();
        let mut leaves = Vec::new();
        port_leaf_paths(&table, "", &mut leaves);
        for leaf in leaves {
            if toml_has_path(layer.document().as_table(), &leaf) {
                warnings.push(format!(
                    "{}: {leaf}: port declarations are read from {PORTS_CONFIG} (or a host ports layer), not from .provenant/config.toml; the key is ignored",
                    config_path.display(),
                ));
            }
        }
    }

    // The host-project ports layer is read from the ProjectId binding
    // directory reported by `config path` (host_project_dir), not from the
    // obsolete 64-digit target-seed key used by older releases. A ports.json
    // filed under that key is never read. Resolve the correct directory through
    // the single binding helper rather than recomputing the layout here, and
    // name it in the warning so an operator can move the file.
    if let Some(dir) = crate::host_project_dir(host_state, project)
        && let Some(key) = project_key_for(project)
    {
        let misplaced = host_state.join("projects").join(&key).join("ports.json");
        if misplaced.is_file() {
            let keys = read_bounded(&misplaced)
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .map(|value| {
                    let mut leaves = Vec::new();
                    port_leaf_paths(&value, "", &mut leaves);
                    leaves
                })
                .unwrap_or_default();
            let declared = if keys.is_empty() {
                "port declarations".to_owned()
            } else {
                keys.join(", ")
            };
            warnings.push(format!(
                "{}: {declared} (target-seed key {key}): host-project ports layers use the binding directory {}; move this file to {} (config path prints it)",
                misplaced.display(),
                dir.display(),
                dir.join("ports.json").display(),
            ));
        }
    }
    warnings
}
