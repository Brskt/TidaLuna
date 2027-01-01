use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct LunaMeta {
    #[serde(rename = "type")]
    pub plugin_type: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<LunaDependency>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct LunaDependency {
    pub name: String,
    #[serde(rename = "storeUrl")]
    pub store_url: String,
    #[serde(rename = "devStoreUrl")]
    pub dev_store_url: Option<String>,
}

/// Parse the `luna` field from a plugin manifest JSON string.
/// - `Ok(None)`: no `luna` field - classic plugin without metadata
/// - `Ok(Some(meta))`: valid `luna` field
/// - `Err(msg)`: `luna` field present but malformed - caller must block the operation
pub(crate) fn parse_luna_meta(manifest: &str) -> Result<Option<LunaMeta>, String> {
    let json: serde_json::Value =
        serde_json::from_str(manifest).map_err(|e| format!("Invalid manifest JSON: {e}"))?;
    match json.get("luna") {
        None => Ok(None),
        Some(luna_value) => serde_json::from_value(luna_value.clone())
            .map(Some)
            .map_err(|e| format!("Invalid luna field in manifest: {e}")),
    }
}

/// Return names of installed plugins that depend on `plugin_name`.
/// Fail-closed: if any other installed row cannot be read, or its manifest has an invalid `luna`
/// field, returns Err (we cannot guarantee the plugin isn't a dependant -> block the operation).
/// The plugin's own row is not scanned: damaged, it would block its own removal for good.
/// A plugin in a dependency cycle with this one is left out: each would hold the other for good.
pub(crate) fn find_dependants(
    conn: &mut Connection,
    plugin_name: &str,
) -> Result<Vec<String>, String> {
    find_dependants_inner(conn, plugin_name, false)
}

/// Return names of installed AND enabled plugins that depend on `plugin_name`.
/// Fail-closed on unreadable rows and invalid manifests, as [`find_dependants`].
pub(crate) fn find_enabled_dependants(
    conn: &mut Connection,
    plugin_name: &str,
) -> Result<Vec<String>, String> {
    find_dependants_inner(conn, plugin_name, true)
}

fn find_dependants_inner(
    conn: &mut Connection,
    plugin_name: &str,
    enabled_only: bool,
) -> Result<Vec<String>, String> {
    let sql = if enabled_only {
        "SELECT name, manifest FROM plugins WHERE installed = 1 AND enabled = 1 AND name != ?1"
    } else {
        "SELECT name, manifest FROM plugins WHERE installed = 1 AND name != ?1"
    };
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("Failed to query plugins: {e}"))?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![plugin_name], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|e| format!("Failed to query plugins: {e}"))?
        .collect::<rusqlite::Result<_>>()
        .map_err(|e| format!("Failed to read plugins: {e}"))?;

    let mut dependants = Vec::new();
    for (name, manifest) in &rows {
        match parse_luna_meta(manifest) {
            Ok(None) => {} // no luna field - not a dependant
            Ok(Some(meta)) => {
                if meta.dependencies.iter().any(|d| d.name == plugin_name) {
                    dependants.push(name.clone());
                }
            }
            Err(msg) => {
                return Err(format!(
                    "Cannot verify dependants: plugin '{name}' has {msg}"
                ));
            }
        }
    }
    if dependants.is_empty() {
        return Ok(dependants);
    }
    let graph =
        DependencyGraph::installed(conn).map_err(|e| format!("Failed to read plugins: {e}"))?;
    dependants.retain(|dependant| graph.path([plugin_name], dependant).is_none());
    Ok(dependants)
}

/// The names a manifest depends on; none when its `luna` field is missing or invalid.
pub(crate) fn dependency_names(manifest: &str) -> Vec<String> {
    parse_luna_meta(manifest)
        .ok()
        .flatten()
        .map(|meta| meta.dependencies.into_iter().map(|d| d.name).collect())
        .unwrap_or_default()
}

/// What each installed plugin depends on, by name, enabled or not.
struct DependencyGraph(HashMap<String, Vec<String>>);

impl DependencyGraph {
    /// A row whose name or manifest does not decode adds no edge: its dependencies are unknown.
    /// A read that fails (damage, a locked store) is an error: the rows past it stay unknown.
    fn installed(conn: &Connection) -> rusqlite::Result<Self> {
        let mut stmt = conn.prepare("SELECT name, manifest FROM plugins WHERE installed = 1")?;
        let mut rows = stmt.query([])?;
        let mut edges = HashMap::new();
        while let Some(row) = rows.next()? {
            if let (Ok(name), Ok(manifest)) = (row.get(0), row.get::<_, String>(1)) {
                edges.insert(name, dependency_names(&manifest));
            }
        }
        Ok(Self(edges))
    }

    /// The shortest chain of dependencies from one of `starts` to `to`, both ends included. One walk
    /// for them all: a manifest can list more names than there are plugins.
    fn path<'a>(
        &'a self,
        starts: impl IntoIterator<Item = &'a str>,
        to: &str,
    ) -> Option<Vec<&'a str>> {
        let mut seen = HashSet::new();
        let mut queue: VecDeque<Vec<&str>> = starts
            .into_iter()
            .filter(|start| seen.insert(*start))
            .map(|start| vec![start])
            .collect();
        while let Some(chain) = queue.pop_front() {
            let last = *chain.last()?;
            if last == to {
                return Some(chain);
            }
            for next in self.0.get(last).into_iter().flatten() {
                if seen.insert(next) {
                    queue.push_back([chain.as_slice(), &[next]].concat());
                }
            }
        }
        None
    }
}

/// The cycle `name` closes when it depends on what `manifest` lists, as `A -> B -> A`. Plugins in a
/// cycle never load at startup: each waits for the other.
pub(crate) fn dependency_cycle(
    conn: &Connection,
    name: &str,
    manifest: &str,
) -> rusqlite::Result<Option<String>> {
    let dependencies = dependency_names(manifest);
    if dependencies.is_empty() {
        return Ok(None);
    }
    let graph = DependencyGraph::installed(conn)?;
    Ok(graph
        .path(dependencies.iter().map(String::as_str), name)
        .map(|chain| format!("{name} -> {}", chain.join(" -> "))))
}

/// Why a plugin's dependencies do not let it run.
pub(crate) enum Unmet {
    /// The dependencies that are not installed or not enabled.
    Missing(Vec<String>),
    /// The manifest or the store could not be read, which says nothing about the dependencies.
    Unreadable(String),
}

/// Check that all dependencies of a plugin are installed AND enabled.
pub(crate) fn check_dependencies_satisfied(conn: &Connection, manifest: &str) -> Result<(), Unmet> {
    let meta = match parse_luna_meta(manifest) {
        Ok(None) => return Ok(()),
        Ok(Some(m)) => m,
        Err(msg) => return Err(Unmet::Unreadable(msg)),
    };

    let mut missing = Vec::new();
    for dep in &meta.dependencies {
        let satisfied: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM plugins WHERE name = ?1 AND installed = 1 AND enabled = 1",
                params![dep.name],
                |row| row.get::<_, i32>(0),
            )
            .map_err(|e| Unmet::Unreadable(format!("DB error: {e}")))?
            > 0;
        if !satisfied {
            missing.push(dep.name.clone());
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Unmet::Missing(missing))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store/dependencies.rs"]
mod tests;
