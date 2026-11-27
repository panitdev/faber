//! The plugin types this host knows, by id and version.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::environments::{PROVIDER, SharedProvider};
use crate::manifest::{Manifest, ManifestError};
use crate::plugin::Plugin;

/// Registered plugin types. Ids are unique; one id may have several versions,
/// because a session keeps the version it last ran with until its next run
/// start (and `on-removed` runs the last bound version).
#[derive(Default, Clone)]
pub struct Registry {
    types: BTreeMap<String, BTreeMap<Version, Arc<dyn Plugin>>>,
    /// Bound to new projects by default.
    defaults: Vec<String>,
    /// Families, by manifest id: one plugin serving every type
    /// `<id>:<name>`, whatever version a binding of it is at. The host makes
    /// such bindings itself, one per thing outside it that serves tools, and
    /// moves their versions as what they serve changes. Only
    /// [`Registry::resolve`] finds them: nothing that binds by type name or
    /// lists the types a user may choose from sees a family.
    families: BTreeMap<String, Arc<dyn Plugin>>,
}

/// A semver, ordered by its numeric core and then by the presence of a
/// pre-release (a release sorts after its own pre-releases).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    core: (u64, u64, u64),
    release: bool,
    text: String,
}

impl Version {
    fn parse(text: &str) -> Version {
        let without_build = text.split_once('+').map_or(text, |(core, _)| core);
        let (core, pre) = match without_build.split_once('-') {
            Some((core, _)) => (core, true),
            None => (without_build, false),
        };
        let mut parts = core.split('.').map(|part| part.parse().unwrap_or(0));
        Version {
            core: (
                parts.next().unwrap_or(0),
                parts.next().unwrap_or(0),
                parts.next().unwrap_or(0),
            ),
            release: !pre,
            text: text.to_owned(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RegisterError {
    #[error("invalid manifest: {}", list(.0))]
    Manifest(Vec<ManifestError>),
    #[error("`{0}` {1} is already registered")]
    Duplicate(String, String),
    #[error("the default config fails the plugin's own validate: {0}")]
    DefaultRefused(String),
    #[error(
        "`{0}` exports `faber:environments/provider` but supplies no provider to route calls to"
    )]
    ProviderMissing(String),
    #[error("`{0}` requests the `daemon` capability but implements no daemon")]
    DaemonMissing(String),
    #[error("`{0}` implements a daemon but does not request the `daemon` capability")]
    DaemonUndeclared(String),
    #[error("`{0}` is a family, which can export, import or run a daemon for no binding")]
    FamilyLinked(String),
}

fn list(errors: &[ManifestError]) -> String {
    errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ")
}

impl Registry {
    pub fn new() -> Self {
        Registry::default()
    }

    /// Registers a plugin type version. `default` binds it to new projects.
    pub fn register(
        &mut self,
        plugin: Arc<dyn Plugin>,
        default: bool,
    ) -> Result<(), RegisterError> {
        let manifest = plugin.manifest().clone();
        manifest.check().map_err(RegisterError::Manifest)?;
        plugin
            .validate(manifest.config.default.clone())
            .map_err(|errors| {
                RegisterError::DefaultRefused(
                    errors
                        .iter()
                        .map(|error| format!("{} {}", error.path, error.message))
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            })?;

        // Provider calls are routed by the core straight to the plugin's
        // native implementation, so naming the export without one would
        // leave every call to its mounts with nowhere to go.
        if plugin.exports().iter().any(|e| e == PROVIDER) && plugin.provider().is_none() {
            return Err(RegisterError::ProviderMissing(manifest.id));
        }

        // A daemon and its capability come together: a requested daemon with
        // nothing to run would never serve its bindings, and an undeclared
        // one would run without the owner having been told.
        match (
            manifest.capabilities.daemon.is_some(),
            plugin.daemon().is_some(),
        ) {
            (true, false) => return Err(RegisterError::DaemonMissing(manifest.id)),
            (false, true) => return Err(RegisterError::DaemonUndeclared(manifest.id)),
            _ => {}
        }

        if self.families.contains_key(&manifest.id) {
            return Err(RegisterError::Duplicate(manifest.id, manifest.version));
        }
        let versions = self.types.entry(manifest.id.clone()).or_default();
        let version = Version::parse(&manifest.version);
        if versions.contains_key(&version) {
            return Err(RegisterError::Duplicate(manifest.id, manifest.version));
        }
        versions.insert(version, plugin);
        if default && !self.defaults.contains(&manifest.id) {
            self.defaults.push(manifest.id);
        }
        Ok(())
    }

    /// Registers a family: `plugin` serves every type `<manifest id>:<name>`.
    /// Its manifest obeys the same rules as any other's, and the family
    /// declares no exports, imports or daemon, which a per-binding type could
    /// not share.
    pub fn register_family(&mut self, plugin: Arc<dyn Plugin>) -> Result<(), RegisterError> {
        let manifest = plugin.manifest().clone();
        manifest.check().map_err(RegisterError::Manifest)?;
        plugin
            .validate(manifest.config.default.clone())
            .map_err(|errors| {
                RegisterError::DefaultRefused(
                    errors
                        .iter()
                        .map(|error| format!("{} {}", error.path, error.message))
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            })?;
        if !plugin.exports().is_empty()
            || !plugin.imports().is_empty()
            || plugin.daemon().is_some()
            || manifest.capabilities.daemon.is_some()
        {
            return Err(RegisterError::FamilyLinked(manifest.id));
        }
        if self.families.contains_key(&manifest.id) || self.types.contains_key(&manifest.id) {
            return Err(RegisterError::Duplicate(manifest.id, manifest.version));
        }
        self.families.insert(manifest.id, plugin);
        Ok(())
    }

    /// What serves a binding of `id` at `version`: that exact version of the
    /// type, or, for `<family>:<name>`, the family, at any version. What run
    /// start opens a binding with.
    pub fn resolve(&self, id: &str, version: &str) -> Option<Arc<dyn Plugin>> {
        self.get(id, version).or_else(|| {
            let (family, name) = id.split_once(':')?;
            if name.is_empty() {
                return None;
            }
            self.families.get(family).map(Arc::clone)
        })
    }

    /// The newest version of a type.
    pub fn latest(&self, id: &str) -> Option<Arc<dyn Plugin>> {
        self.types
            .get(id)?
            .last_key_value()
            .map(|(_, plugin)| Arc::clone(plugin))
    }

    /// An exact version of a type.
    pub fn get(&self, id: &str, version: &str) -> Option<Arc<dyn Plugin>> {
        self.types
            .get(id)?
            .iter()
            .find(|(registered, _)| registered.text == version)
            .map(|(_, plugin)| Arc::clone(plugin))
    }

    /// Every type, newest version each, in id order.
    pub fn manifests(&self) -> Vec<Manifest> {
        self.types
            .values()
            .filter_map(|versions| versions.last_key_value())
            .map(|(_, plugin)| plugin.manifest().clone())
            .collect()
    }

    /// The types a new project gets, in registration order.
    pub fn defaults(&self) -> Vec<Arc<dyn Plugin>> {
        self.defaults
            .iter()
            .filter_map(|id| self.latest(id))
            .collect()
    }

    /// The provider of an exact version of a type, when it serves mounts.
    pub fn provider(&self, id: &str, version: &str) -> Option<SharedProvider> {
        self.get(id, version)?.provider()
    }

    /// Which type exports an interface, if any registered one does.
    pub fn exporters(&self, interface: &str) -> Vec<String> {
        self.types
            .iter()
            .filter(|(_, versions)| {
                versions
                    .values()
                    .any(|plugin| plugin.exports().iter().any(|e| e == interface))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_by_semver_not_text() {
        let mut versions = [
            Version::parse("1.10.0"),
            Version::parse("1.2.0"),
            Version::parse("1.10.0-rc.1"),
        ];
        versions.sort();
        let ordered: Vec<&str> = versions.iter().map(|v| v.text.as_str()).collect();
        assert_eq!(ordered, ["1.2.0", "1.10.0-rc.1", "1.10.0"]);
    }
}
