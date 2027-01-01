//! Local live-chat identities are independent of the operator mailbox certificate.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    context: String,
    namespace: String,
    agents: BTreeMap<String, Transport>,
}
#[derive(Deserialize, Clone)]
#[serde(tag = "via", rename_all = "lowercase", deny_unknown_fields)]
enum Transport {
    Direct {},
    Proxy {
        #[serde(rename = "serverName")]
        server_name: String,
        #[serde(rename = "caFile")]
        ca_file: PathBuf,
        #[serde(default, rename = "tokenEnv")]
        token_env: String,
        companion: String,
    },
}
#[derive(Default)]
pub struct Identity(Option<(String, Profile)>);

#[derive(Clone)]
pub enum Route {
    #[cfg(feature = "proxy")]
    Published(grove_proxy_cli::Invitation),
    Direct {
        name: Option<String>,
    },
    Proxy {
        name: String,
        server_name: String,
        ca_file: PathBuf,
        token_env: String,
        companion: String,
    },
}
impl Route {
    pub fn proxy_token_env(&self) -> Option<&str> {
        match self {
            #[cfg(feature = "proxy")]
            Self::Published(_) => Some("CODEX_PROXY_TOKEN"),
            Self::Proxy { token_env, .. } if !token_env.is_empty() => Some(token_env),
            _ => None,
        }
    }
    pub fn label(&self) -> String {
        match self {
            Self::Direct { name: None, .. } => "direct".into(),
            Self::Direct {
                name: Some(name), ..
            } => format!("direct · {name}"),
            #[cfg(feature = "proxy")]
            Self::Published(i) => format!("proxy · {}", i.user),
            Self::Proxy { name, .. } => format!("proxy · {name}"),
        }
    }

    pub fn connection_hint(&self) -> &'static str {
        match self {
            #[cfg(feature = "proxy")]
            Self::Published(_) => "Proxy unavailable · check invitation, TLS and CODEX_PROXY_TOKEN",
            Self::Proxy { .. } => "Proxy unavailable · check token, TLS and agent access",
            Self::Direct { .. } => "Chat unavailable · check Grove identity and gateway access",
        }
    }
}
pub fn valid_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}
impl Identity {
    pub fn load(id: Option<String>, ctx: &str, ns: &str) -> Result<Self> {
        let Some(id) = id else {
            return Ok(Self::default());
        };
        ensure!(valid_id(&id), "Invalid live chat identity");
        let path = crate::chat::directory()?
            .join("identities")
            .join(format!("{id}.json"));
        let raw = std::fs::read(&path).with_context(|| format!("Read {}", path.display()))?;
        Self::parse(id, &raw, ctx, ns)
    }
    fn parse(id: String, raw: &[u8], ctx: &str, ns: &str) -> Result<Self> {
        let profile: Profile = serde_json::from_slice(raw)
            .map_err(|_| anyhow::anyhow!("Invalid Grove live chat profile"))?;
        ensure!(
            profile.context == ctx && profile.namespace == ns,
            "Live chat identity belongs to another context or namespace"
        );
        Ok(Self(Some((id, profile))))
    }
    pub fn route(&self, uid: &str) -> Result<Route> {
        let Some((name, profile)) = &self.0 else {
            return Ok(Route::Direct { name: None });
        };
        match profile
            .agents
            .get(uid)
            .context("Agent UID missing from live chat profile")?
        {
            Transport::Direct {} => Ok(Route::Direct {
                name: Some(name.clone()),
            }),
            Transport::Proxy {
                server_name,
                ca_file,
                token_env,
                companion,
            } => {
                ensure!(
                    !companion.is_empty()
                        && companion.len() <= 63
                        && companion
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                    "Invalid companion"
                );
                ensure!(ca_file.is_absolute(), "caFile must be absolute");
                ensure!(
                    token_env
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                    "Invalid tokenEnv"
                );
                Ok(Route::Proxy {
                    name: name.clone(),
                    server_name: server_name.clone(),
                    ca_file: ca_file.clone(),
                    token_env: token_env.clone(),
                    companion: companion.clone(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routes_are_explicit_and_scoped() {
        let raw = br#"{"context":"c","namespace":"ns","agents":{
            "a":{"via":"direct"},
            "b":{"via":"proxy","companion":"shared","caFile":"/ca","tokenEnv":"TOKEN","serverName":"proxy.test"}
        }}"#;
        let parse = |ctx, ns| Identity::parse("alice".into(), raw, ctx, ns);
        assert!(parse("other", "ns").is_err());
        assert!(parse("c", "other").is_err());
        let i = parse("c", "ns").unwrap();
        assert!(matches!(
            Identity::default().route("a"),
            Ok(Route::Direct { name: None, .. })
        ));
        assert_eq!(i.route("a").unwrap().label(), "direct · alice");
        assert!(i.route("unknown").is_err());
        assert!(matches!(i.route("b").unwrap(),Route::Proxy{companion,..} if companion=="shared"));
    }
}
