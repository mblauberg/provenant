use std::ffi::OsString;

pub(super) fn apply(environment: &mut Vec<(OsString, OsString)>, receipt: &serde_json::Value) {
    let Some(entries) = receipt
        .get("cache_env")
        .and_then(serde_json::Value::as_array)
    else {
        return;
    };
    for entry in entries {
        let (Some(name), Some(path)) = (
            entry.get("name").and_then(serde_json::Value::as_str),
            entry.get("path").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let name = OsString::from(name);
        environment.retain(|(existing, _)| existing != &name);
        environment.push((name, OsString::from(path)));
    }
}

#[cfg(test)]
mod tests {
    use super::apply;
    use std::ffi::{OsStr, OsString};

    #[test]
    fn project_declared_cache_environment_reaches_the_lane() {
        let receipt = serde_json::json!({
            "cache_env": [
                {"name": "CARGO_TARGET_DIR", "path": "/shared/build/target"},
                {"name": "build_cache", "path": "/shared/build"}
            ]
        });
        let mut environment = vec![
            (OsString::from("PATH"), OsString::from("/usr/bin")),
            (
                OsString::from("CARGO_TARGET_DIR"),
                OsString::from("/tmp/target"),
            ),
        ];

        apply(&mut environment, &receipt);

        assert_eq!(
            environment
                .iter()
                .find(|(name, _)| name == OsStr::new("CARGO_TARGET_DIR"))
                .map(|(_, value)| value.as_os_str()),
            Some(OsStr::new("/shared/build/target"))
        );
        assert_eq!(
            environment
                .iter()
                .find(|(name, _)| name == OsStr::new("build_cache"))
                .map(|(_, value)| value.as_os_str()),
            Some(OsStr::new("/shared/build"))
        );
        assert_eq!(
            environment.len(),
            3,
            "declared values replace matching keys"
        );
    }
}
