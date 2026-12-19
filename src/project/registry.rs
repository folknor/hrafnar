use anyhow::{Result, bail};
use std::collections::BTreeMap;

/// Validate this host's registry, `projects` in its `table` (`[_hosts.<key>]`
/// as written). Only this host's: another machine's project names are that
/// machine's business, and a clash in them must not stop this one loading.
pub(crate) fn check_projects(
    names: &BTreeMap<String, String>,
    table: &str,
    layer: &str,
) -> Result<()> {
    let at = format!("{}.projects] ({layer} config)", table.trim_end_matches(']'));
    let mut folded = std::collections::HashMap::new();
    for name in names.keys() {
        if let Err(why) = check_name(name) {
            bail!("{at}: {why}");
        }
        if let Some(prev) = folded.insert(name.to_ascii_lowercase(), name) {
            bail!("{at}: '{prev}' and '{name}' differ only in case, and names match ignoring case");
        }
    }
    Ok(())
}

/// A registry key must be a name: anything spelled as a path could never be
/// selected by it, so it is refused where it is written.
pub fn check_name(name: &str) -> std::result::Result<(), String> {
    if name.trim().is_empty() {
        return Err("a project name cannot be empty".to_string());
    }
    if super::is_path(name) {
        return Err(format!(
            "'{name}' is spelled like a path, so `-C {name}` would never look it up"
        ));
    }
    if name.ends_with('/') || name.chars().any(char::is_whitespace) {
        return Err(format!(
            "'{name}' has a trailing slash or whitespace, which no selector can match"
        ));
    }
    Ok(())
}
