//! Human-controlled allocations. The direct OpenShell CLI reserves the full limit.
use crate::resources::Agent;
use anyhow::{ensure, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Size {
    #[schemars(range(min = 1))]
    pub cpu_millis: u32,
    #[serde(rename = "memoryMiB")]
    #[schemars(range(min = 1))]
    pub memory_mib: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Allocation {
    pub agent: Size,
    /// Applied independently to each tools sandbox.
    pub tools: Size,
    /// One shared GPU allocation for the agent's shell.
    #[serde(default)]
    pub gpu: bool,
}

impl Default for Allocation {
    fn default() -> Self {
        Self {
            agent: Size {
                cpu_millis: 2000,
                memory_mib: 4096,
            },
            tools: Size {
                cpu_millis: 1000,
                memory_mib: 1024,
            },
            gpu: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    pub defaults: Allocation,
    pub maximum: Size,
    pub shared_gpu: bool,
}

impl Policy {
    pub fn load() -> Result<Self> {
        let policy = match std::env::var("GROVE_SANDBOX_RESOURCES") {
            Ok(s) => serde_json::from_str(&s)?,
            Err(std::env::VarError::NotPresent) => Self {
                defaults: Allocation::default(),
                maximum: Size {
                    cpu_millis: 2000,
                    memory_mib: 4096,
                },
                shared_gpu: false,
            },
            Err(e) => return Err(e.into()),
        };
        policy.check(policy.defaults, true)?;
        Ok(policy)
    }

    pub fn check(&self, allocation: Allocation, secure: bool) -> Result<()> {
        for size in [allocation.agent, allocation.tools] {
            ensure!(
                (1..=self.maximum.cpu_millis).contains(&size.cpu_millis),
                "CPU must be between 1 and {} millicores",
                self.maximum.cpu_millis
            );
            ensure!(
                (1..=self.maximum.memory_mib).contains(&size.memory_mib),
                "Memory must be between 1 and {} MiB",
                self.maximum.memory_mib
            );
        }
        ensure!(
            !allocation.gpu || !secure,
            "GPU requires a standard sandbox. Secure isolation cannot be downgraded."
        );
        ensure!(
            !allocation.gpu || self.shared_gpu,
            "Shared GPU access is disabled on this deployment"
        );
        Ok(())
    }
}

impl Agent {
    pub fn allocation(&self) -> Result<Allocation> {
        let policy = Policy::load()?;
        let allocation = if let Some(l) = &self.spec.pinned {
            l.resources.unwrap_or_default()
        } else {
            self.spec.resources.unwrap_or(policy.defaults)
        };
        policy.check(allocation, self.runtime_class()?.is_some())?;
        Ok(allocation)
    }
}

impl Allocation {
    pub fn configure_agent<'a>(
        self,
        cmd: &mut Command,
        secure_class: Option<&'a str>,
    ) -> Result<Option<&'a str>> {
        self.agent.args(cmd);
        if self.gpu {
            ensure!(
                secure_class.is_none(),
                "Shared GPU requires standard isolation"
            );
            cmd.args(["--gpu", "1"]);
            return Ok(Some("grove-nvidia"));
        }
        Ok(secure_class)
    }
}

impl Size {
    pub fn args(self, cmd: &mut Command) {
        cmd.args([
            "--cpu",
            &format!("{}m", self.cpu_millis),
            "--memory",
            &format!("{}Mi", self.memory_mib),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounds_and_isolation() {
        let mut policy = Policy {
            defaults: Allocation::default(),
            maximum: Size {
                cpu_millis: 4000,
                memory_mib: 8192,
            },
            shared_gpu: false,
        };
        let mut r = policy.defaults;
        policy.check(r, true).unwrap();
        r.tools.cpu_millis = 0;
        assert!(policy.check(r, false).is_err());
        r.tools.cpu_millis = 250;
        r.agent.memory_mib = 8193;
        assert!(policy.check(r, false).is_err());
        r.agent.memory_mib = 8192;
        r.gpu = true;
        assert!(policy.check(r, false).is_err());
        policy.shared_gpu = true;
        assert!(policy.check(r, true).is_err());
        policy.check(r, false).unwrap();
        let mut gpu = Command::new("openshell");
        assert_eq!(
            r.configure_agent(&mut gpu, None).unwrap(),
            Some("grove-nvidia")
        );
        assert_eq!(
            gpu.as_std().get_args().collect::<Vec<_>>(),
            ["--cpu", "2000m", "--memory", "8192Mi", "--gpu", "1"]
        );
        assert!(r
            .configure_agent(&mut Command::new("openshell"), Some("kata"))
            .is_err());
        r.gpu = false;
        let mut secure = Command::new("openshell");
        assert_eq!(
            r.configure_agent(&mut secure, Some("kata")).unwrap(),
            Some("kata")
        );
        assert!(!secure.as_std().get_args().any(|a| a == "--gpu"));
        let mut cmd = Command::new("openshell");
        r.tools.args(&mut cmd);
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            ["--cpu", "250m", "--memory", "1024Mi"]
        );
    }
}
