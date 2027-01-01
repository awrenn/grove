use super::Client;
use anyhow::{Context, Result, bail, ensure};
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use std::{
    io::{Read, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub struct Terminal {
    child: Box<dyn Child + Send + Sync>,
    input: Box<dyn Write + Send>,
    output: mpsc::Receiver<Vec<u8>>,
    screen: vt100::Parser,
    _home: TempDir,
}
impl Terminal {
    pub fn spawn(mut cmd: CommandBuilder) -> Result<Self> {
        let home = tempfile::tempdir()?;
        std::fs::write(
            home.path().join("config.toml"),
            "check_for_update_on_startup = false\n",
        )?;
        cmd.env("CODEX_HOME", home.path());
        cmd.env("TERM", "xterm-256color");
        let pair = native_pty_system().openpty(PtySize {
            rows: 55,
            cols: 180,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut reader = pair.master.try_clone_reader()?;
        let input = pair.master.take_writer()?;
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let (tx, output) = mpsc::sync_channel(128);
        thread::spawn(move || {
            let mut buf = [0; 8192];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            output,
            screen: vt100::Parser::new(55, 180, 0),
            _home: home,
        })
    }
    fn write(&mut self, text: &str) -> Result<()> {
        self.input.write_all(text.as_bytes())?;
        self.input.flush()?;
        Ok(())
    }
    pub fn until(
        &mut self,
        timeout: Duration,
        stage: &str,
        ready: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut query = vec![];
        loop {
            ensure!(
                self.child.try_wait()?.is_none(),
                "terminal exited during {stage}"
            );
            if ready(&self.screen.screen().contents()) {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "timeout during {stage}");
            let bytes = self
                .output
                .recv_timeout(left)
                .with_context(|| format!("waiting for {stage}"))?;
            for b in bytes {
                self.screen.process(&[b]);
                if b == 27 {
                    query.clear()
                }
                if query.len() < 16 {
                    query.push(b)
                }
                if query == b"\x1b[6n" {
                    let (r, c) = self.screen.screen().cursor_position();
                    self.write(&format!("\x1b[{};{}R", r + 1, c + 1))?;
                }
            }
        }
    }
    pub fn ready(&mut self, client: Client, resume: Option<&str>) -> Result<()> {
        self.until(
            Duration::from_secs(45),
            "client readiness",
            |s| match client {
                Client::Codex => s.contains('›') && resume.is_none_or(|marker| s.contains(marker)),
                Client::Grove => {
                    s.contains(" Message ")
                        && match resume {
                            None => s.contains("First send starts a new thread"),
                            Some(marker) => s.contains("Idle") && s.contains(marker),
                        }
                }
            },
        )
    }
    pub fn send(&mut self, client: Client, prompt: &str) -> Result<()> {
        if !prompt.is_ascii() || prompt.contains(char::is_control) {
            bail!("unsafe terminal input")
        }
        match client {
            Client::Codex => self.write(&format!("\x1b[200~{prompt}\x1b[201~"))?,
            Client::Grove => self.write(prompt)?,
        }
        let tail = &prompt[prompt.len().saturating_sub(12)..];
        self.until(Duration::from_secs(10), "composer echo", |s| {
            s.contains(tail)
        })?;
        self.write("\r")
    }
}
impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.write("\x03\x03");
        for _ in 0..20 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
#[test]
fn terminal_drives_a_real_pty_and_handles_cursor_queries() -> Result<()> {
    let mut cmd = CommandBuilder::new("sh");
    cmd.args(["-c",r#"stty raw -echo; printf '\033[6n'; dd bs=1 count=6 2>/dev/null | grep -Fq '[1;1R' && printf ready; read x; printf 'seen-%s' "$x"; read y"#]);
    let mut term = Terminal::spawn(cmd)?;
    term.until(Duration::from_secs(3), "cursor", |s| s.contains("ready"))?;
    term.write("probe\n")?;
    term.until(Duration::from_secs(3), "reply", |s| {
        s.contains("seen-probe")
    })
}
