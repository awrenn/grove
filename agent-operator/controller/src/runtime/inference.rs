//! Deployment-owned inference endpoint and optional OpenShell binding.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Inference {
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    api_key_env: Option<String>,
}

impl Inference {
    pub(crate) fn deployment() -> Result<Self> {
        match std::env::var("GROVE_INFERENCE") {
            Ok(raw) => Self::parse(&raw),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        let v: Self = serde_json::from_str(raw)?;
        if let Some(url) = &v.base_url {
            let uri: axum::http::Uri = url.parse()?;
            ensure!(
                matches!(uri.scheme_str(), Some("http" | "https"))
                    && uri.host().is_some_and(|h| !h.is_empty())
                    && !url.contains(['@', '#', '?'])
                    && uri.query().is_none(),
                "invalid inference URL"
            );
        }
        if let Some(m) = &v.model {
            ensure!(
                !m.is_empty()
                    && m.len() <= 256
                    && !m.contains(|c: char| c.is_whitespace() || c.is_control()),
                "invalid inference model"
            );
        }
        match (&v.provider, &v.api_key_env) {
            (None, None) => (),
            (Some(p), Some(k)) => {
                ensure!(
                    v.base_url.is_some()
                        && p.starts_with(|c: char| c.is_ascii_alphanumeric())
                        && p.bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                    "invalid inference provider"
                );
                ensure!(
                    k.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
                        && k.bytes()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
                        && !k.starts_with("GROVE_"),
                    "invalid inference credential variable"
                );
            }
            _ => anyhow::bail!("inference provider and apiKeyEnv must be configured together"),
        }
        Ok(v)
    }

    pub(crate) fn resolve(mut self, runtime: Option<&RuntimePolicy>) -> Self {
        if let Some(model) =
            runtime.and_then(|r| r.inference.as_ref().map(|i| &i.model).or(r.model.as_ref()))
        {
            self.model = Some(model.clone());
        }
        self
    }

    pub(super) fn attach(&self, c: &mut Command) {
        if let Some(p) = &self.provider {
            c.arg("--provider").arg(p);
        }
    }

    pub(super) fn launch(&self) -> Value {
        if self.base_url.is_none() && self.model.is_none() {
            return Value::Null;
        }
        json!({"baseUrl": self.base_url,"model":self.model,"apiKeyEnv":self.api_key_env})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_is_attached_only_to_the_agent_command() -> Result<()> {
        let config = Inference::parse(
            r#"{"model":"primary","baseUrl":"https://example.org/v1","provider":"workspace-model","apiKeyEnv":"MODEL_KEY"}"#,
        )?;
        let mut cmd = Command::new("openshell");
        Inference::default().attach(&mut cmd);
        assert_eq!(cmd.as_std().get_args().count(), 0);
        config.attach(&mut cmd);
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            ["--provider", "workspace-model"]
        );
        assert_eq!(
            config.launch(),
            json!({"model":"primary","baseUrl":"https://example.org/v1","apiKeyEnv":"MODEL_KEY"})
        );
        assert_eq!(Inference::default().launch(), Value::Null);
        Ok(())
    }

    #[test]
    fn rejects_inline_secrets_incomplete_bindings_and_invalid_urls() {
        for raw in [
            r#"{"apiKey":"secret"}"#,
            r#"{"provider":"x"}"#,
            r#"{"apiKeyEnv":"KEY"}"#,
            r#"{"baseUrl":"http://example.org","provider":"x","apiKeyEnv":"GROVE_RUNTIME_TOKEN"}"#,
            r#"{"baseUrl":"https://user:secret@example.org"}"#,
            r#"{"baseUrl":"https://example.org?token=secret"}"#,
            r#"{"baseUrl":"file:///tmp/model"}"#,
        ] {
            assert!(Inference::parse(raw).is_err());
        }
    }

    #[test]
    fn resident_label_checks_the_resolved_inference() -> Result<()> {
        let cfg = json!({"image":"agent","entrypoint":["/agent"]});
        let pin: RuntimePolicy =
            serde_json::from_value(json!({"inference":{"model":"org/model-1.5:fast"}}))?;
        let first = Inference::parse(r#"{"baseUrl":"http://router/v1","model":"primary"}"#)?;
        let pinned = first.clone().resolve(Some(&pin));
        assert_eq!(pinned.launch()["model"], "org/model-1.5:fast");
        let row = json!({"phase":"Ready","labels":{("agents.grove/runtime-revision"):runtime_revision(&cfg,&pinned)}});
        let changed = Inference::parse(r#"{"baseUrl":"http://router/v1","model":"secondary"}"#)?;
        assert!(!needs_runtime(
            true,
            &row,
            &cfg,
            &changed.resolve(Some(&pin))
        ));
        assert!(needs_runtime(true, &row, &cfg, &first));
        assert!(!needs_runtime(false, &row, &cfg, &first));
        let moved = Inference::parse(r#"{"baseUrl":"http://other/v1"}"#)?.resolve(Some(&pin));
        assert!(needs_runtime(true, &row, &cfg, &moved));
        Ok(())
    }
}
