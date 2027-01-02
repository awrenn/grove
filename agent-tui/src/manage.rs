//! Confirm against the original agent even if a fleet delta moves the selection.
use super::*;
use grove::model::Agent;
use ratatui::{
    prelude::*,
    widgets::{Block, Clear, Paragraph, Wrap},
};
use serde_json::{Value, json};

enum Stage {
    Confirm,
    Editing(sizing::Editor),
    Sending(mpsc::Receiver<Result<Value>>),
    Done(String),
}

pub struct Dialog {
    name: String,
    uid: String,
    action: &'static str,
    typed: String,
    stage: Stage,
}

impl Dialog {
    pub fn new(a: &Agent) -> Self {
        Self {
            name: a.name.clone(),
            uid: a.uid.clone(),
            action: if a.state == "Suspended" {
                "resume"
            } else {
                "suspend"
            },
            typed: String::new(),
            stage: Stage::Confirm,
        }
    }

    fn start(target: &(String, String), req: Value) -> Stage {
        let (tx, rx) = mpsc::channel();
        let (ctx, ns) = target.clone();
        thread::spawn(move || {
            let _ = tx.send(send(&ctx, &ns, req));
        });
        Stage::Sending(rx)
    }
    pub fn resources(a: &Agent, target: &(String, String)) -> Self {
        Self {
            action: "resources",
            stage: Self::start(
                target,
                json!({"identity":"agent","action":"resources","name":a.name,"uid":a.uid}),
            ),
            ..Self::new(a)
        }
    }
    pub fn retire(a: &Agent) -> Self {
        Self {
            action: "retire",
            ..Self::new(a)
        }
    }

    fn request(&self, current: Option<&Agent>) -> Result<Value> {
        let a = current.context("Agent unavailable. Check the connection and selection.")?;
        anyhow::ensure!(
            a.uid == self.uid
                && a.name == self.name
                && a.state != "Deleting"
                && !a.retired()
                && if self.action == "retire" {
                    self.typed == self.name && a.name != "shepherd"
                } else {
                    (self.action == "resume") == (a.state == "Suspended")
                },
            "Agent changed. Select it again."
        );
        Ok(json!({"identity":"agent","action":self.action,"name":self.name,"uid":self.uid}))
    }

    fn width(&self) -> u16 {
        (self.name.len() as u16 + if self.action == "retire" { 16 } else { 6 }).max(48)
    }

    pub fn key(
        &mut self,
        key: K,
        current: Option<&Agent>,
        target: &(String, String),
        area: Rect,
    ) -> bool {
        match self.stage {
            Stage::Sending(_) => return false,
            Stage::Done(_) => return matches!(key, K::Enter | K::Esc),
            Stage::Editing(ref mut editor) => {
                if key == K::Esc {
                    return true;
                }
                if area.width < 52 || area.height < 18 {
                    return false;
                }
                if key != K::Enter {
                    editor.key(key);
                    return false;
                }
                if !current.is_some_and(|a| {
                    a.uid == self.uid
                        && a.name == self.name
                        && !a.retired()
                        && a.state != "Deleting"
                }) {
                    self.stage = Stage::Done("Selection changed. Reopen resources.".into());
                } else if let Ok(req) = editor.save(&self.name, &self.uid) {
                    self.stage = Self::start(target, req);
                }
                return false;
            }
            Stage::Confirm => {}
        }
        if key == K::Esc {
            return true;
        }
        if area.width < self.width() || area.height < 10 {
            return false;
        }
        if self.action == "retire" {
            match key {
                K::Char(c) if c.is_ascii() && self.typed.len() < self.name.len() => {
                    self.typed.push(c)
                }
                K::Backspace => {
                    self.typed.pop();
                }
                _ => {}
            }
            if self.typed != self.name {
                return false;
            }
        }
        if key == K::Enter {
            self.stage = match self.request(current) {
                Err(e) => Stage::Done(e.to_string()),
                Ok(req) => Self::start(target, req),
            };
        }
        false
    }

    pub fn poll(&mut self) -> bool {
        let Stage::Sending(rx) = &self.stage else {
            return false;
        };
        let result = match rx.try_recv() {
            Ok(Ok(v)) if self.action == "resources" => {
                self.stage = if let Some(msg) = v["problem"].as_str() {
                    Stage::Done(msg.into())
                } else if v["saved"] == true {
                    Stage::Done("Resources saved for new runs.".into())
                } else {
                    match sizing::Editor::new(v) {
                        Ok(e) => Stage::Editing(e),
                        Err(e) => Stage::Done(e.to_string()),
                    }
                };
                return true;
            }
            Ok(Ok(_)) => format!("Operator accepted the {} request.", self.action),
            Ok(Err(e)) => format!("Request failed · {e}"),
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(_) => "Result unknown. Check agent state.".into(),
        };
        self.stage = Stage::Done(result);
        true
    }

    pub fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let color = Color::LightCyan;
        let w = area.width.min(self.width().max(58));
        let editing = matches!(self.stage, Stage::Editing(_));
        let h = area.height.min(if editing { 18 } else { 10 });
        let rect = Rect::new((area.width - w) / 2, (area.height - h) / 2, w, h);
        frame.render_widget(Clear, rect);
        if (editing && (area.width < 52 || area.height < 18))
            || (!editing && (area.width < self.width() || area.height < 10))
        {
            frame.render_widget(Paragraph::new("Enlarge window · Esc cancel"), rect);
            return;
        }
        let mut lines = vec![Line::from(self.name.as_str()).bold(), Line::default()];
        match &self.stage {
            Stage::Editing(e) => lines.extend(e.lines()),
            Stage::Confirm if self.action == "retire" => {
                lines.push(
                    Line::from("Permanent. Children move to the parent.").fg(Color::LightRed),
                );
                lines.push("Schedules stop. Archive before release.".into());
                lines.push(format!("Type name: {}", self.typed).into());
                lines.push(Line::from("Enter retire    Esc cancel").fg(color));
            }
            Stage::Confirm => {
                match self.action {
                    "resume" => lines.push("Allow new runs again.".into()),
                    _ => lines.push("Block new runs. Let active work finish.".into()),
                }
                lines.push(Line::default());
                lines.push(Line::from(format!("Enter {}    Esc cancel", self.action)).fg(color));
            }
            Stage::Sending(_) => lines.push("Waiting for the operator…".into()),
            Stage::Done(result) => {
                lines.push(result.as_str().into());
                lines.push(Line::default());
                lines.push("Enter or Esc to close".into());
            }
        }
        let block = Block::bordered()
            .title(format!(" Agent · {} ", self.action))
            .border_style(color)
            .padding(ratatui::widgets::Padding::uniform(1));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .wrap(Wrap { trim: false }),
            rect,
        );
    }
}

fn send(ctx: &str, ns: &str, req: Value) -> Result<Value> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(20), async {
                let pods = events::operator_connection(ctx, ns).await?;
                let uid = req["uid"].clone();
                let reply = chat::identity_rpc(&pods, req).await?;
                anyhow::ensure!(
                    reply["uid"] == uid,
                    "Unexpected response. Check agent state."
                );
                Ok(reply)
            })
            .await
            .context("Timed out. Check agent state before retrying.")?
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn agent(uid: &str) -> Agent {
        Agent {
            name: "worker".into(),
            uid: uid.into(),
            state: "Enabled".into(),
            owner: String::new(),
            profiles: String::new(),
            runtime: String::new(),
            appearance: Value::Null,
            doodles: Default::default(),
            inactive: false,
        }
    }

    #[test]
    fn retirement_requires_typed_name_and_original_uid() {
        let mut a = agent("original");
        let mut d = Dialog::retire(&a);
        let target = (String::new(), String::new());
        let area = Rect::new(0, 0, 80, 24);
        d.key(K::Enter, Some(&a), &target, area);
        assert!(matches!(d.stage, Stage::Confirm));
        assert!(d.request(Some(&a)).is_err());
        for ch in a.name.chars() {
            d.key(K::Char(ch), Some(&a), &target, area);
        }
        assert_eq!(d.request(Some(&a)).unwrap()["action"], "retire");
        assert!(d.request(Some(&agent("new"))).is_err());
        for state in ["Retiring", "Retired"] {
            a.state = state.into();
            assert!(d.request(Some(&a)).is_err());
            assert!(Dialog::new(&a).request(Some(&a)).is_err());
        }
        assert!(d.key(K::Esc, Some(&a), &target, area));
    }

    #[test]
    fn suspension_is_explicit_and_distinct_from_inactivity() {
        let mut a = agent("original");
        a.inactive = true;
        let d = Dialog::new(&a);
        assert_eq!(
            d.request(Some(&a)).unwrap(),
            json!({"identity":"agent","action":"suspend","name":"worker","uid":"original"})
        );
        a.state = "Suspended".into();
        assert!(d.request(Some(&a)).is_err());
        assert_eq!(
            Dialog::new(&a).request(Some(&a)).unwrap()["action"],
            "resume"
        );
    }

    #[test]
    fn suspend_requires_original_live_target() {
        let mut a = agent("original");
        let mut d = Dialog::new(&a);
        let target = (String::new(), String::new());
        let rect = Rect::new(0, 0, 48, 10);
        assert!(d.request(None).is_err());
        assert!(d.request(Some(&agent("replacement"))).is_err());
        let mut neighbor = agent("other");
        neighbor.name = "neighbor".into();
        assert!(d.request(Some(&neighbor)).is_err());
        a.state = "Deleting".into();
        assert!(d.request(Some(&a)).is_err());
        assert!(d.key(K::Esc, Some(&a), &target, rect));
    }

    #[test]
    fn duplicate_enter_does_not_repeat_a_request() {
        let a = agent("original");
        let mut d = Dialog::new(&a);
        let (tx, rx) = mpsc::channel();
        d.stage = Stage::Sending(rx);
        assert!(!d.key(
            K::Enter,
            Some(&a),
            &Default::default(),
            Rect::new(0, 0, 80, 20)
        ));
        assert!(!d.poll());
        tx.send(Err(anyhow::anyhow!("operator required"))).unwrap();
        assert!(d.poll());
        assert!(matches!(d.stage,Stage::Done(ref text) if text.contains("operator required")));
    }
}
