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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    allow_uninspected_credentials: bool,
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
        ensure!(
            !v.allow_uninspected_credentials || v.base_url.is_some(),
            "inference.allowUninspectedCredentials requires baseUrl"
        );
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

    // Resolve before pinning so creation and the live policy check use the
    // same endpoint. Never add a network grant or change a tool policy.
    pub(crate) fn configure_network(&self, settings: &mut Value) -> Result<()> {
        if !self.allow_uninspected_credentials {
            return Ok(());
        }
        let url: axum::http::Uri = self
            .base_url
            .as_deref()
            .context("missing inference baseUrl")?
            .parse()?;
        let host = url.host().context("missing inference host")?;
        let port = url
            .port_u16()
            .unwrap_or(if url.scheme_str() == Some("https") {
                443
            } else {
                80
            });
        let prefix = url.path().trim_end_matches('/');
        ensure!(
            !host.contains('*')
                && !prefix.contains(['*', '?', '[', ']', '{', '}'])
                && !prefix.split('/').any(|s| matches!(s, "." | "..")),
            "inference baseUrl must have a literal host and path"
        );
        let path = format!("{prefix}/**");
        let mut matches = settings
            .get_mut("agentNetwork")
            .and_then(Value::as_object_mut)
            .context("missing agentNetwork")?
            .values_mut()
            .filter_map(|policy| policy.get_mut("endpoints")?.as_array_mut())
            .flatten()
            .filter(|endpoint| {
                endpoint["host"] == host
                    && endpoint["port"] == port
                    && endpoint["protocol"] == "rest"
                    && endpoint["path"] == path
            });
        let endpoint = matches.next().context(
            "inference.allowUninspectedCredentials requires a REST endpoint matching baseUrl host, port and path followed by /**"
        )?;
        ensure!(
            matches.next().is_none(),
            "ambiguous inference network endpoint"
        );
        ensure!(
            endpoint["request_body_credential_rewrite"] != true,
            "inference body credential rewriting conflicts with allowUninspectedCredentials"
        );
        endpoint["allow_uninspected_credentials"] = json!(true);
        Ok(())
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
    fn inspection_exception_is_pinned_to_the_inference_endpoint() -> Result<()> {
        let endpoint =
            json!({"host":"router","port":8000,"protocol":"rest","path":"/v1/**","access":"full"});
        let original = json!({"policy":{"filesystem_policy":{"read_write":["/tmp"]}},
            "agentBinaries":[{"path":"/agent"}],"agentNetwork":{"models":{"binaries":[{"path":"/agent"}],
            "endpoints":[endpoint,{"host":"router","port":8000,"protocol":"rest","path":"/other/**"}]}},
            "toolsPolicy":{"network_policies":{"model":{"endpoints":[endpoint]}}}});
        let mut settings = original.clone();
        let default = Inference::parse(r#"{"baseUrl":"http://router:8000/v1/"}"#)?;
        default.configure_network(&mut settings)?;
        assert_eq!(settings, original);
        assert!(json!(default).get("allowUninspectedCredentials").is_none());
        let opt = Inference::parse(
            r#"{"baseUrl":"http://router:8000/v1/","allowUninspectedCredentials":true}"#,
        )?;
        opt.configure_network(&mut settings)?;
        let mut expected = original.clone();
        expected["agentNetwork"]["models"]["endpoints"][0]["allow_uninspected_credentials"] =
            json!(true);
        assert_eq!(settings, expected);
        assert_eq!(opt.launch(), default.launch());
        let pinned: Inference = serde_json::from_value(json!(opt))?;
        assert_eq!(pinned, opt);
        let expected_policy = owner_policy(&settings, "tools", 12345, "run", false)?;
        let row = json!({"id":"owner","workspace":"test","phase":"Ready","labels":{"attempt":"a"}});
        let mut live = row.clone();
        live["policy"] = expected_policy.clone();
        plan::check_live_owner(&row, &live, &expected_policy)?;
        let mut no_exception = owner_policy(&original, "tools", 12345, "run", false)?;
        assert!(plan::check_live_owner(&row, &live, &no_exception).is_err());
        no_exception["network_policies"]["models"]["endpoints"][0]
            ["allow_uninspected_credentials"] = json!(true);
        assert_eq!(expected_policy, no_exception);
        assert_ne!(
            runtime_revision(&settings, &opt),
            runtime_revision(&settings, &default)
        );
        for (key, value) in [
            ("host", json!("other")),
            ("port", json!(8001)),
            ("path", json!("/**")),
            ("protocol", json!("tcp")),
            ("request_body_credential_rewrite", json!(true)),
        ] {
            let mut bad = original.clone();
            bad["agentNetwork"]["models"]["endpoints"][0][key] = value;
            let before = bad.clone();
            assert!(opt.configure_network(&mut bad).is_err(), "{key}");
            assert_eq!(bad, before);
        }
        let mut duplicate = original;
        duplicate["agentNetwork"]["models"]["endpoints"][1] = endpoint;
        assert!(opt.configure_network(&mut duplicate).is_err());
        assert!(Inference::parse(r#"{"allowUninspectedCredentials":true}"#).is_err());
        Ok(())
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
