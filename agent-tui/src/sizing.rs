use super::*;
use ratatui::prelude::*;
use serde_json::{Value, json};

pub struct Editor {
    data: Value,
    fields: [String; 4],
    selected: usize,
    replace: bool,
    gpu: bool,
    inherit: bool,
}
impl Editor {
    pub fn new(data: Value) -> Result<Self> {
        let s = &data["resources"];
        let edit = Self {
            fields: Self::values(s)?,
            selected: 0,
            replace: true,
            gpu: s["gpu"].as_bool().context("Missing GPU setting")?,
            inherit: data["inherited"] == true,
            data,
        };
        // A lowered ceiling must still let operators correct an old allocation.
        for field in ["cpuMillis", "memoryMiB"] {
            anyhow::ensure!(
                edit.data["maximum"][field].is_u64(),
                "Missing deployment maximum"
            );
        }
        Ok(edit)
    }
    fn values(s: &Value) -> Result<[String; 4]> {
        let get = |role: &str, key: &str| {
            s[role][key]
                .as_u64()
                .map(|v| v.to_string())
                .context("Missing resource size")
        };
        Ok([
            get("agent", "cpuMillis")?,
            get("agent", "memoryMiB")?,
            get("tools", "cpuMillis")?,
            get("tools", "memoryMiB")?,
        ])
    }
    fn available(&self) -> bool {
        self.data["secure"] == false && self.data["sharedGpu"] == true
    }
    fn check(&self) -> Result<()> {
        for (i, v) in self.fields.iter().enumerate() {
            let bound = &self.data["maximum"][if i % 2 == 0 { "cpuMillis" } else { "memoryMiB" }];
            anyhow::ensure!(bound.is_u64(), "Missing deployment maximum");
            if !self.inherit {
                anyhow::ensure!(
                    v.parse::<u64>()
                        .is_ok_and(|n| n > 0 && n <= bound.as_u64().unwrap()),
                    "Use positive values within the deployment limits"
                );
            }
        }
        Ok(())
    }
    pub fn key(&mut self, key: K) {
        match key {
            K::Tab | K::Down | K::Up | K::BackTab => {
                self.selected = (self.selected
                    + if matches!(key, K::Up | K::BackTab) {
                        3
                    } else {
                        1
                    })
                    % 4;
                self.replace = true;
            }
            K::Char('d') => {
                if let Ok(values) = Self::values(&self.data["defaults"]) {
                    self.fields = values;
                    self.inherit = true;
                    self.gpu = false;
                    self.replace = true;
                }
            }
            K::Char('g') if self.available() || self.gpu => {
                self.gpu = !self.gpu;
                self.inherit = false;
            }
            K::Char(c) if c.is_ascii_digit() => {
                let v = &mut self.fields[self.selected];
                if self.replace {
                    v.clear();
                }
                if v.len() < 10 {
                    v.push(c);
                }
                self.replace = false;
                self.inherit = false;
            }
            K::Backspace => {
                self.fields[self.selected].pop();
                self.replace = false;
                self.inherit = false;
            }
            _ => {}
        }
    }
    pub fn save(&self, name: &str, uid: &str) -> Result<Value> {
        self.check()?;
        anyhow::ensure!(!self.gpu || self.available(), "Shared GPU unavailable");
        let n = |i: usize| self.fields[i].parse::<u32>();
        let resources = if self.inherit {
            Value::Null
        } else {
            json!({"agent":{"cpuMillis":n(0)?,"memoryMiB":n(1)?},"tools":{"cpuMillis":n(2)?,"memoryMiB":n(3)?},"gpu":self.gpu})
        };
        let previous = if self.data["inherited"] == true {
            Value::Null
        } else {
            self.data["resources"].clone()
        };
        Ok(
            json!({"identity":"agent","action":"setResources","name":name,"uid":uid,"resources":resources,"previous":previous}),
        )
    }
    pub fn lines(&self) -> Vec<Line<'static>> {
        let mode = if self.data["secure"] == true {
            "Secure"
        } else {
            "Standard"
        };
        let source = if self.inherit {
            "Deployment defaults"
        } else {
            "Custom"
        };
        let mut out = vec![
            format!("{mode} · {source}").into(),
            "Request = limit for each sandbox".into(),
            Line::default(),
        ];
        for (i, label) in [
            "Agent CPU (m)",
            "Agent memory (MiB)",
            "Tools CPU (m)",
            "Tools memory (MiB)",
        ]
        .iter()
        .enumerate()
        {
            let max = &self.data["maximum"][if i % 2 == 0 { "cpuMillis" } else { "memoryMiB" }];
            let line = Line::from(format!("{label:20} {:>10}  max {max}", self.fields[i]));
            out.push(if i == self.selected {
                line.black().on_light_cyan()
            } else {
                line
            });
        }
        out.push(
            if self.gpu {
                "Agent GPU   1 shared · g disable"
            } else if self.available() {
                "Agent GPU   Off · g enable shared"
            } else {
                "Agent GPU   Unavailable"
            }
            .into(),
        );
        out.push(Line::default());
        out.push("Tab field · d defaults · Esc cancel".into());
        out.push(if self.check().is_err() {
            "Enter a positive value within each maximum".red().into()
        } else {
            "Enter save · applies to new runs".into()
        });
        out
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edits_and_resets() {
        let s = json!({"agent":{"cpuMillis":2000,"memoryMiB":4096},"tools":{"cpuMillis":1000,"memoryMiB":1024},"gpu":false});
        let mut e=Editor::new(json!({"resources":s,"defaults":s,"maximum":s["agent"],"secure":true,"inherited":true,"sharedGpu":true})).unwrap();
        e.key(K::Tab);
        e.key(K::Char('0'));
        assert!(e.save("fern", "id").is_err());
        e.key(K::Char('5'));
        e.key(K::Char('g'));
        let req = e.save("fern", "id").unwrap();
        assert_eq!(req["resources"]["agent"]["memoryMiB"], 5);
        assert_eq!(req["resources"]["gpu"], false);
        assert!(req["previous"].is_null());
        e.key(K::Char('d'));
        assert!(e.save("fern", "id").unwrap()["resources"].is_null());
    }
}
