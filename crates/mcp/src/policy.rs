//! Which URLs a connection's supplier may name, and what it authenticates
//! with.

use async_trait::async_trait;
use secrecy::SecretString;
use url::Url;

use crate::Refused;

/// Decides whether a supplier may point a connection at a URL. Runs before
/// the [`Egress`](crate::Egress) guard, which every connection passes
/// whatever its policy says.
pub trait UrlPolicy: Send + Sync {
    fn admit(&self, url: &Url) -> Result<(), Refused>;
}

/// Every URL the egress guard allows.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnyUrl;

impl UrlPolicy for AnyUrl {
    fn admit(&self, _url: &Url) -> Result<(), Refused> {
        Ok(())
    }
}

/// Only URLs that are one of a set of registered resource URIs. URIs are
/// compared canonically, as Surge compares them: scheme and host are
/// case-insensitive, a default port is the same as none, and a trailing
/// slash makes no difference. A URI with a query or fragment never matches.
#[derive(Clone, Debug, Default)]
pub struct RegisteredResources {
    uris: Vec<String>,
}

impl RegisteredResources {
    pub fn new<'a>(uris: impl IntoIterator<Item = &'a str>) -> Self {
        RegisteredResources {
            uris: uris
                .into_iter()
                .filter_map(|uri| Url::parse(uri).ok())
                .filter_map(|url| canonical(&url))
                .collect(),
        }
    }
}

impl UrlPolicy for RegisteredResources {
    fn admit(&self, url: &Url) -> Result<(), Refused> {
        match canonical(url) {
            Some(uri) if self.uris.contains(&uri) => Ok(()),
            _ => Err(Refused::NotRegistered),
        }
    }
}

/// A resource URI's canonical form, or `None` for one that cannot be a
/// resource. `Url` already lowercases the scheme and host and drops a
/// default port.
fn canonical(url: &Url) -> Option<String> {
    if url.query().is_some() || url.fragment().is_some() || url.cannot_be_a_base() {
        return None;
    }
    let text = url.as_str();
    Some(text.strip_suffix('/').unwrap_or(text).to_owned())
}

/// What a connection authenticates with. Asked once each time a connection
/// opens, so an implementation that refreshes (OAuth) hands each new
/// connection a current token.
#[async_trait]
pub trait Credential: Send + Sync {
    /// The bearer token, without the `Bearer ` prefix, or `None` to send no
    /// `Authorization` header.
    async fn bearer(&self) -> Result<Option<SecretString>, CredentialError>;
}

/// A token that never changes, as an app supplies one.
pub struct StaticBearer(SecretString);

impl StaticBearer {
    pub fn new(token: SecretString) -> Self {
        StaticBearer(token)
    }
}

#[async_trait]
impl Credential for StaticBearer {
    async fn bearer(&self) -> Result<Option<SecretString>, CredentialError> {
        Ok(Some(self.0.clone()))
    }
}

/// No credential: a server that needs none.
pub struct Anonymous;

#[async_trait]
impl Credential for Anonymous {
    async fn bearer(&self) -> Result<Option<SecretString>, CredentialError> {
        Ok(None)
    }
}

/// A credential that could not produce a token. Its text is shown to
/// whoever can fix it, so it never carries the token.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CredentialError(pub String);

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn registered_resources_match_canonically() {
        let policy = RegisteredResources::new(["https://Tools.Example.com:443/api/mcp/"]);
        assert_eq!(
            policy.admit(&url("https://tools.example.com/api/mcp")),
            Ok(())
        );
        assert_eq!(
            policy.admit(&url("https://tools.example.com/api/mcp/")),
            Ok(())
        );
        assert_eq!(
            policy.admit(&url("HTTPS://TOOLS.example.com/api/mcp")),
            Ok(())
        );
    }

    #[test]
    fn registered_resources_refuse_anything_else() {
        let policy = RegisteredResources::new(["https://tools.example.com/api/mcp"]);
        for other in [
            "https://tools.example.com/api/mcp/extra",
            "https://tools.example.com/api",
            "https://tools.example.com:8443/api/mcp",
            "http://tools.example.com/api/mcp",
            "https://tools.example.com/api/mcp?x=1",
            "https://tools.example.com/api/mcp#x",
            "https://evil.example.com/api/mcp",
        ] {
            assert_eq!(
                policy.admit(&url(other)),
                Err(Refused::NotRegistered),
                "{other}"
            );
        }
    }

    #[test]
    fn a_registered_uri_with_a_query_registers_nothing() {
        let policy = RegisteredResources::new(["https://tools.example.com/mcp?x=1"]);
        assert_eq!(
            policy.admit(&url("https://tools.example.com/mcp")),
            Err(Refused::NotRegistered)
        );
    }
}
