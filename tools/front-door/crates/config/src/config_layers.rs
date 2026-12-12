use provenant_records::Limits;
use std::{
    io::Read,
    path::{Path, PathBuf},
};
use toml_edit::{DocumentMut, Item, Value};

/// One parsed `config.toml` layer, with the source used by setting families.
/// Parsing and opening every layered config file belongs to this resolver;
/// readers select typed fields from the resulting document.
#[derive(Clone)]
pub struct ConfigLayer {
    pub source: provenant_records::Source,
    pub path: PathBuf,
    bytes: Vec<u8>,
    document: DocumentMut,
}

impl std::fmt::Debug for ConfigLayer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigLayer")
            .field("source", &self.source)
            .field("path", &self.path)
            .field("byte_len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl ConfigLayer {
    pub fn document(&self) -> &DocumentMut {
        &self.document
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Look up a dotted path, accepting either nested tables or a quoted
    /// dotted key at any table level.
    pub fn get_path(&self, path: &str) -> Option<&Item> {
        fn lookup<'a>(table: &'a dyn toml_edit::TableLike, path: &str) -> Option<&'a Item> {
            if let Some(item) = table.get(path) {
                return Some(item);
            }
            let (head, tail) = path.split_once('.')?;
            lookup(table.get(head)?.as_table_like()?, tail)
        }
        lookup(self.document.as_table(), path)
    }

    /// Flatten a table's leaves into the same dotted paths used by config
    /// callers, including keys written as quoted dotted strings.
    pub fn values_under(&self, prefix: &str) -> Vec<(String, serde_json::Value)> {
        let mut out = Vec::new();
        let Some(item) = self.get_path(prefix) else {
            return out;
        };
        if let Some(table) = item.as_table_like() {
            flatten_json(table, prefix, &mut out);
        } else if let Some(value) = json_value(item) {
            out.push((prefix.to_owned(), value));
        }
        out
    }
}

/// Ordered config layers for one project. Host-project remains a distinct
/// source here even when a domain later reports it as host-owned.
#[derive(Clone, Debug, Default)]
pub struct ConfigLayers {
    layers: Vec<ConfigLayer>,
    issues: Vec<ConfigLayerIssue>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ConfigLayerIssue {
    pub layer: provenant_records::Layer,
    pub path: PathBuf,
    pub reason: String,
    pub(crate) bytes: Option<Vec<u8>>,
}

impl std::fmt::Debug for ConfigLayerIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfigLayerIssue")
            .field("layer", &self.layer)
            .field("path", &self.path)
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

impl ConfigLayers {
    pub fn layers(&self) -> &[ConfigLayer] {
        &self.layers
    }

    pub fn issues(&self) -> &[ConfigLayerIssue] {
        &self.issues
    }

    /// Return the declared value from every available layer, in source order.
    pub fn candidates(&self, key: &str) -> Vec<provenant_records::Sourced<serde_json::Value>> {
        self.layers
            .iter()
            .filter_map(|layer| {
                let value = json_value(layer.get_path(key)?)?;
                Some(provenant_records::Sourced {
                    value,
                    source: provenant_records::Source::at(
                        layer.source.layer,
                        format!("{}#{key}", layer.path.display()),
                    ),
                })
            })
            .collect()
    }
}

fn json_value(item: &Item) -> Option<serde_json::Value> {
    match item.as_value()? {
        Value::Boolean(value) => Some(serde_json::Value::Bool(*value.value())),
        Value::Integer(value) => Some(serde_json::Value::from(*value.value())),
        Value::Float(value) => {
            serde_json::Number::from_f64(*value.value()).map(serde_json::Value::Number)
        }
        Value::String(value) => Some(serde_json::Value::from(value.value().as_str())),
        Value::Array(items) => items
            .iter()
            .map(|item| json_value(&Item::Value(item.clone())))
            .collect::<Option<Vec<_>>>()
            .map(serde_json::Value::Array),
        Value::InlineTable(table) => table
            .iter()
            .map(|(key, value)| Some((key.to_owned(), json_value(&Item::Value(value.clone()))?)))
            .collect::<Option<serde_json::Map<_, _>>>()
            .map(serde_json::Value::Object),
        Value::Datetime(_) => None,
    }
}

pub(crate) fn item_json_value(item: &Item) -> Option<serde_json::Value> {
    json_value(item)
}

fn flatten_json(
    table: &dyn toml_edit::TableLike,
    prefix: &str,
    out: &mut Vec<(String, serde_json::Value)>,
) {
    for (key, item) in table.iter() {
        let name = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        if let Some(nested) = item.as_table_like() {
            flatten_json(nested, &name, out);
        } else if let Some(value) = json_value(item) {
            out.push((name, value));
        }
    }
}

pub(crate) fn section_values(text: &str, section: &str) -> Vec<(String, serde_json::Value)> {
    let mut values = Vec::new();
    let Ok(document) = text.parse::<DocumentMut>() else {
        return values;
    };
    if let Some(table) = document.get(section).and_then(Item::as_table_like) {
        flatten_json(table, "", &mut values);
    }
    values
}

/// Read host, host-project and project config files through one bounded,
/// no-follow parser. Missing or invalid optional layers are skipped; callers
/// that need a hard host schema error first use [`config_show`].
pub fn read_config_layers(state: &Path, project: Option<&Path>) -> ConfigLayers {
    let mut result = ConfigLayers::default();
    let host = state.join("config.toml");
    match read_config_layer(&host, provenant_records::Layer::Host) {
        Ok(Some(layer)) => result.layers.push(layer),
        Ok(None) => {}
        Err(issue) => result.issues.push(issue),
    }
    if let Some(project) = project {
        if let Some(path) =
            crate::host_project_dir(state, project).map(|dir| dir.join("config.toml"))
        {
            match read_config_layer(&path, provenant_records::Layer::HostProject) {
                Ok(Some(layer)) => result.layers.push(layer),
                Ok(None) => {}
                Err(issue) => result.issues.push(issue),
            }
        }
        let path = project.join(".provenant/config.toml");
        match read_config_layer(&path, provenant_records::Layer::Project) {
            Ok(Some(layer)) => result.layers.push(layer),
            Ok(None) => {}
            Err(issue) => result.issues.push(issue),
        }
    }
    result
}

/// Read a project's optional config layer through the same bounded, no-follow
/// parser used by the resolver. The byte length lets a strict family enforce
/// a narrower limit without reopening or reparsing the file.
pub fn read_project_config_layer(project: &Path) -> Result<Option<ConfigLayer>, ConfigLayerIssue> {
    let path = project.join(".provenant/config.toml");
    read_config_layer(&path, provenant_records::Layer::Project)
}

fn read_config_layer(
    path: &Path,
    layer: provenant_records::Layer,
) -> Result<Option<ConfigLayer>, ConfigLayerIssue> {
    let issue = |reason: String, bytes: Option<Vec<u8>>| ConfigLayerIssue {
        layer,
        path: path.to_path_buf(),
        reason,
        bytes,
    };
    let parent = path
        .parent()
        .ok_or_else(|| issue("invalid layer path".to_owned(), None))?;
    let name = path
        .file_name()
        .ok_or_else(|| issue("invalid layer path".to_owned(), None))?;
    let directory = match provenant_os::fs::Directory::open_anchor(parent) {
        Ok(directory) => directory,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(issue(error.to_string(), None)),
    };
    let file = match directory.open_read(name) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(issue(error.to_string(), None)),
    };
    let mut bytes = Vec::new();
    file.take(Limits::CONFIG.max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| issue(error.to_string(), None))?;
    if bytes.len() as u64 > Limits::CONFIG.max_bytes {
        return Err(issue("config exceeds size limit".to_owned(), Some(bytes)));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| issue("config is not UTF-8".to_owned(), Some(bytes.clone())))?;
    let document = text
        .parse::<DocumentMut>()
        .map_err(|_| issue("invalid TOML".to_owned(), Some(bytes.clone())))?;
    Ok(Some(ConfigLayer {
        source: provenant_records::Source::at(layer, path.display().to_string()),
        path: path.to_path_buf(),
        bytes,
        document,
    }))
}

#[cfg(test)]
mod config_reader_boundary_tests {
    use std::{
        fs, io,
        path::{Path, PathBuf},
    };

    fn rust_sources(path: &Path, output: &mut Vec<PathBuf>) -> io::Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                rust_sources(&path, output)?;
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                output.push(path);
            }
        }
        Ok(())
    }

    #[test]
    fn production_config_settings_have_one_raw_reader() -> io::Result<()> {
        let front_door = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let roots = [front_door.join("crates"), front_door.join("src")];
        // The editor reads the current document so it can preserve comments;
        // install migrations structurally rewrite old config spellings. Neither
        // is a runtime setting reader. `harness.rs` reads TOML selectors from
        // receipt-owned provider config files, not layered Provenant config.
        let exceptions = [
            front_door.join("crates/config/src/config_layers.rs"),
            front_door.join("crates/config/src/loader.rs"),
            front_door.join("crates/config/src/edit.rs"),
            front_door.join("crates/config/src/harness.rs"),
            front_door.join("src/install/migrations.rs"),
        ];
        let mut sources = Vec::new();
        for root in roots {
            rust_sources(&root, &mut sources)?;
        }
        let mut violations = Vec::new();
        for path in sources {
            if exceptions.contains(&path) {
                continue;
            }
            if path
                .components()
                .any(|component| component.as_os_str() == "tests")
                || path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name == "tests.rs"
                            || name.starts_with("tests_")
                            || name.ends_with("_tests.rs")
                    })
            {
                continue;
            }
            let source = fs::read_to_string(&path)?;
            let production = source
                .split_once("#[cfg(test)]")
                .map_or(source.as_str(), |(production, _)| production);
            if production
                .trim_start()
                .starts_with("#[allow(unused_imports)]\nuse super::*;")
                && production.contains("#[test]")
            {
                continue;
            }
            let layered_path = production.contains("REPOSITORY_CONFIG")
                || production.contains(".provenant/config.toml")
                || production.contains("join(\"config.toml\")")
                || production.contains("open_read(OsStr::new(\"config.toml\"))");
            if !layered_path {
                continue;
            }
            let raw_document_parse = production.contains("parse::<toml_edit::DocumentMut>")
                || production.contains("toml_edit::DocumentMut =")
                || production.contains("toml_edit::de::from_str(text)")
                || production.contains("toml_edit::de::from_str(&text)")
                || production.contains("toml::from_str::<") && production.contains("config.toml");
            let raw_file_read = production.contains("open_read(OsStr::new(\"config.toml\"))")
                || production.contains("read_to_string(&mut text)")
                || production.contains("std::fs::read_to_string")
                || production.contains("read_to_string(path)");
            if raw_document_parse || raw_file_read {
                violations.push(path.display().to_string());
            }
        }
        assert!(
            violations.is_empty(),
            "runtime config TOML reads must use the config resolver: {violations:?}"
        );
        Ok(())
    }
}
