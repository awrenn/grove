use grove::{appearance, chat, events, model, ui};

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode as K, KeyEventKind, KeyModifiers};
use model::Fleet;
use ratatui::{DefaultTerminal, Terminal, backend::TestBackend};
use std::{
    env,
    io::{self, IsTerminal, Write},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use ui::{Page, View};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    gateway: Option<String>,
}

fn configured_context() -> Result<Option<String>> {
    let Some(home) = env::home_dir() else {
        return Ok(None);
    };
    let path = home.join(".grove/config");
    let contents = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.with_context(|| format!("Read {}", path.display()))?,
    };
    let config: Config =
        toml::from_str(&contents).with_context(|| format!("Parse {}", path.display()))?;
    config
        .gateway
        .as_deref()
        .map(grove::network::context)
        .transpose()
        .with_context(|| format!("Invalid gateway in {}", path.display()))
}

fn resolve_context(explicit: Option<String>) -> Result<String> {
    if let Some(name) = explicit {
        anyhow::ensure!(!name.trim().is_empty(), "Empty context");
        return Ok(name);
    }
    if let Some(endpoint) = env::var_os("GROVE_GATEWAY") {
        return grove::network::context(endpoint.to_str().context("Invalid GROVE_GATEWAY")?);
    }
    if let Some(context) = configured_context()? {
        return Ok(context);
    }
    kube::config::Kubeconfig::read()?
        .current_context
        .filter(|v| !v.is_empty())
        .context("Set kubeconfig current-context or pass --context NAME")
}

mod manage;
mod sizing;
mod token;
fn main() -> Result<()> {
    let mut context = None;
    let mut namespace = std::env::var("GROVE_NAMESPACE")
        .unwrap_or_else(|_| option_env!("GROVE_NAMESPACE").unwrap_or("grove").into());
    let mut check = None;
    let mut native = false;
    let mut sidebar = false;
    let mut options = chat::codex::Options::default();
    let mut initial = None;
    let mut identity = env::var_os("GROVE_IDENTITY")
        .map(|v| {
            v.into_string()
                .map_err(|_| anyhow::anyhow!("Invalid GROVE_IDENTITY"))
        })
        .transpose()?;
    let mut once = !io::stdout().is_terminal();
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "render" => {
                anyhow::ensure!(
                    args.next().as_deref() == Some("--input"),
                    "Expected grove render --input JSON"
                );
                let input: serde_json::Value = serde_json::from_str(
                    &args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("Missing JSON input"))?,
                )?;
                anyhow::ensure!(args.next().is_none(), "Unexpected render arguments");
                let styles = appearance::edit(serde_json::json!({}), &input, true)
                    .map_err(anyhow::Error::msg)?;
                println!(
                    "{}",
                    appearance::render(
                        "grove",
                        &styles,
                        io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none()
                    )
                );
                return Ok(());
            }
            #[cfg(feature = "proxy")]
            "plugin" => return proxy_cli::plugin(context, &namespace, args.collect()),
            #[cfg(feature = "proxy")]
            "proxy" => return proxy_cli::run(context, &namespace, args.collect()),
            "connect" | "token" | "rotate-key" | "revoke-key" | "revoke-token" => {
                return token::run(&resolve_context(context)?, &namespace, &arg, args.collect());
            }
            "logout" => return chat::auth("", &namespace, &arg, args.collect()),
            "login" | "credentials" => {
                return chat::auth(&resolve_context(context)?, &namespace, &arg, args.collect());
            }
            "identity" | "users" | "agent" => {
                return chat::identity(
                    &resolve_context(context)?,
                    &namespace,
                    &arg,
                    args.collect(),
                );
            }
            "--identity" => {
                identity = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("Expected identity name"))?,
                )
            }
            "--gateway" | "--context" => {
                anyhow::ensure!(context.is_none(), "Choose either --gateway or --context");
                let value = args.next().context("Expected a connection target")?;
                context = Some(if arg == "--gateway" {
                    grove::network::context(&value)?
                } else {
                    value
                });
            }
            "-n" | "--namespace" => {
                namespace = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("Expected namespace"))?
            }
            "--model" => {
                let model = args.next().context("Expected a model")?;
                anyhow::ensure!(
                    !model.trim().is_empty() && !model.starts_with('-'),
                    "Invalid model"
                );
                options.model = Some(model);
            }
            "--thread" => {
                let id = args.next().context("Expected new or a thread ID")?;
                anyhow::ensure!(
                    id == "new"
                        || (id.len() == 36
                            && id.bytes().enumerate().all(|(i, b)| {
                                if matches!(i, 8 | 13 | 18 | 23) {
                                    b == b'-'
                                } else {
                                    b.is_ascii_hexdigit()
                                }
                            })),
                    "Expected new or a UUID"
                );
                options.thread = Some(id);
            }
            "--check-chat" | "--codex" | "--chat" => {
                sidebar = arg == "--chat";
                anyhow::ensure!(check.is_none(), "Choose one live operation");
                native = arg == "--codex";
                check = Some(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("Expected an agent name"))?,
                )
            }
            "--once" => once = true,
            "-h" | "--help" => {
                println!(
                    "grove [--gateway HOST[:PORT] | --context NAME] [-n NAMESPACE] [--identity NAME] [--once | --check-chat AGENT | --codex AGENT | --chat AGENT] [--thread new|UUID] [--model MODEL]\nConnection priority: --gateway or --context, GROVE_GATEWAY, ~/.grove/config, kubeconfig.\nTab or c cycles views. 1 Tree   2 Runs   3 Field   s Suspend/resume   S Show/hide suspended and retired   R Retire   w Create subagent   b order   z cave   m Chat\ngrove login certificate | passkey | api | ssh PUBLIC_KEY | oidc PROVIDER [--request NAME]\ngrove logout\ngrove credentials list | pending | approve ID | reject ID | revoke ID | link PROVIDER | add METHOD | replace ID METHOD [--user NAME] [--expires UNIX_TIME]\ngrove agent request JSON\ngrove identity init --username NAME | status | devices | requests | renew | history\ngrove identity request --username NAME\ngrove users create NAME --request FILE --kube-user SUBJECT [--workspace NAME --openshell PATH]\ngrove users rbac grant|revoke NAME --kube-user SUBJECT [--workspace NAME --openshell PATH (grant only)]\ngrove users pending | approve ID | list | audit | disconnect NAME | suspend NAME | resume NAME\ngrove render --input JSON"
                );
                #[cfg(feature = "proxy")]
                println!("grove proxy --help\n{}", grove_proxy_cli::ssh::USAGE);
                println!(
                    "grove connect AGENT --service NAME | grove token AGENT [--service NAME] [--json] | rotate-key AGENT | revoke-key AGENT KID | revoke-token AGENT JTI"
                );
                return Ok(());
            }
            _ => bail!("Unknown option {arg}"),
        }
    }
    let context = resolve_context(context)?;
    chat::prepare_session(&context, &namespace)?;
    let profile = identity.clone();
    let prefer_saved = options.thread.is_none();
    let identity = chat::codex::Identity::load(identity, &context, &namespace)?;
    let target = format!("{context} / {namespace}");
    anyhow::ensure!(
        (options.thread.is_none() && options.model.is_none()) || native || sidebar,
        "--thread and --model require --codex or --chat"
    );
    if let Some(name) = check {
        let uid = Fleet::resolve(&context, &namespace, &name)?;
        if native {
            return chat::codex::launch(
                &context,
                &namespace,
                &name,
                &uid,
                &identity.route(&uid)?,
                &options,
            );
        }
        if sidebar {
            anyhow::ensure!(!once, "--chat requires a terminal");
            let dest = chat::Target {
                context: context.clone(),
                namespace: namespace.clone(),
                name,
                uid: uid.clone(),
            };
            initial = Some(chat::Chat::open(chat::codex::open_thread(
                dest,
                identity.route(&uid)?,
                options,
            )));
        } else {
            return chat::codex::check(&context, &namespace, &name, &uid, &identity.route(&uid)?);
        }
    }
    if once {
        let f = Fleet::load(&context, &namespace)?;
        let mut view = View::default();
        view.step(&f, 0);
        let mut term = Terminal::new(TestBackend::new(
            110,
            (f.agents.len().min(1000) as u16 + 10).max(24),
        ))?;
        term.draw(|frame| ui::draw(frame, &f, &mut view, &target, "snapshot", false))?;
        let mut stdout = io::stdout().lock();
        for row in term.backend().buffer().content.chunks(110) {
            let text: String = row.iter().map(|cell| cell.symbol()).collect();
            if let Err(e) = writeln!(stdout, "{}", text.trim_end()) {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    break;
                }
                return Err(e.into());
            }
        }
        return Ok(());
    }
    let state = ui::state::State::load(&context, &namespace, profile.as_deref());
    if prefer_saved && let Some(panel) = initial.as_mut() {
        panel.prefer_thread(state.thread(panel.agent_uid()));
    }
    let mut term = ratatui::init();
    let result = (|| {
        crossterm::execute!(io::stdout(), event::EnableBracketedPaste)?;
        watch(
            &mut term, context, namespace, target, identity, initial, state,
        )
    })();
    let _ = crossterm::execute!(io::stdout(), event::DisableBracketedPaste);
    ratatui::restore();
    result
}

fn watch(
    term: &mut DefaultTerminal,
    context: String,
    namespace: String,
    target: String,
    identity: chat::codex::Identity,
    mut chat: Option<chat::Chat>,
    mut state: ui::state::State,
) -> Result<()> {
    let chat_target = (context.clone(), namespace.clone());
    let enrolled = Fleet::connected(&context)?;
    let (feed, restart) = events::listen(context.clone(), namespace.clone(), enrolled);
    let mut live = model::Live::default();
    let (tx, rx) = mpsc::channel();
    let (refresh, requests) = mpsc::sync_channel::<(u64, Option<String>)>(1);
    thread::spawn(move || {
        while let Ok((generation, cursor)) = requests.recv() {
            let result = model::PageData::load(&context, &namespace, enrolled, cursor.as_deref());
            if tx.send((generation, cursor, result)).is_err() {
                break;
            }
        }
    });
    let mut f = Fleet::default();
    let mut v = state.view(chat.is_some());
    let mut loaded = false;
    let mut notice = None;
    let mut dialog: Option<manage::Dialog> = None;
    let mut failure = None;
    let mut last = None::<Instant>;
    let mut busy = false;
    let mut pages = Vec::<String>::new();
    if v.page == Page::Runs {
        pages.push(String::new());
    }
    let mut fleet_changed = !enrolled;
    let mut dirty = true;
    loop {
        let now = chrono::Utc::now().timestamp();
        let mut redraw = live.tick(&mut f, now);
        if !busy && fleet_changed && (!enrolled || v.connected == Some(true)) {
            fleet_changed = false;
            if enrolled {
                live.history(&mut f, Default::default(), now);
                redraw = true;
            }
            if !enrolled || !pages.is_empty() {
                refresh.send((live.generation, pages.last().cloned()))?;
                busy = true;
            }
            dirty = true;
        }
        if let Ok((generation, cursor, result)) = rx.try_recv() {
            busy = false;
            if generation != live.generation || cursor.as_ref() != pages.last() {
                fleet_changed = true;
                continue;
            }
            dirty = true;
            match result {
                Ok(model::PageData::History(page)) => {
                    live.history(&mut f, page, now);
                    state.restore_selection(&mut v, &f, true);
                    redraw = true;
                    failure = None;
                }
                Ok(model::PageData::Snapshot(new)) => {
                    f = new;
                    loaded = true;
                    state.restore_selection(&mut v, &f, true);
                    v.refresh(&f, chat.as_ref().map(chat::Chat::agent_uid));
                    failure = None;
                    last = Some(Instant::now());
                }
                Err(e) => failure = Some(e),
            }
        }
        for update in feed.try_iter().take(128) {
            dirty = true;
            match update {
                events::Update::Fleet { snapshot, change } => {
                    if snapshot {
                        v.connected = Some(true);
                        failure = None;
                        last = Some(Instant::now());
                        fleet_changed = !pages.is_empty();
                        if let Some(panel) = chat.as_mut() {
                            panel.invalidate(None);
                        }
                    }
                    live.apply(&mut f, change, now, snapshot);
                    if snapshot {
                        loaded = true;
                        state.restore_selection(&mut v, &f, false);
                    }
                    redraw = true;
                }
                events::Update::Connected => {
                    fleet_changed |= v.connected == Some(false);
                    v.connected = Some(true);
                    if let Some(panel) = chat.as_mut() {
                        panel.invalidate(None);
                    }
                }
                events::Update::RunsChanged => fleet_changed = true,
                events::Update::Offline => {
                    v.connected = Some(false);
                    if enrolled {
                        loaded = false;
                        live.reset(&mut f);
                        redraw = true;
                        failure = Some(anyhow::anyhow!("Fleet stream disconnected"));
                    }
                }
                events::Update::Message(link) => {
                    if let Some(panel) = chat.as_mut() {
                        panel.invalidate(Some(&link));
                    }
                    fleet_changed |= !enrolled
                        && [&link.source, &link.destination]
                            .iter()
                            .any(|id| !id.starts_with("human:") && f.agent(id).is_none());
                    v.pulse(link);
                }
            }
        }
        if redraw {
            v.refresh(&f, chat.as_ref().map(chat::Chat::agent_uid));
            dirty = true;
        }
        if !v.links.is_empty() {
            v.links.retain(|link| link.at.elapsed() < events::TTL);
            dirty = true;
        }
        if let Some(chat) = chat.as_mut() {
            chat.tick();
        }
        v.chat_bubble = chat
            .as_ref()
            .filter(|panel| panel.agent_uid() == v.selected)
            .and_then(chat::Chat::bubble);
        dirty |= dialog.as_mut().is_some_and(manage::Dialog::poll);
        if dirty || v.page == Page::Field || chat.is_some() {
            let status = match &failure {
                Some(e) => {
                    if last.is_some() {
                        format!("STALE · {e}")
                    } else {
                        format!("OFFLINE · {e}")
                    }
                }
                None if busy => "Refreshing…".into(),
                None if enrolled && v.connected != Some(true) => "Connecting…".into(),
                None if enrolled => "Live".into(),
                None => "Kubernetes snapshot".into(),
            };
            let status = notice.map(String::from).unwrap_or(status);
            term.draw(|frame| {
                if let Some(panel) = chat.as_ref().filter(|p| p.is_tower()) {
                    panel.draw(frame, frame.area(), &f);
                } else if let Some(panel) = chat.as_ref() {
                    let (field, side) = ui::chat_layout(frame.area());
                    ui::draw_in(
                        frame,
                        field,
                        &f,
                        &mut v,
                        &target,
                        &status,
                        failure.is_some(),
                    );
                    panel.draw(frame, side, &f);
                } else {
                    ui::draw(
                        frame,
                        &f,
                        &mut v,
                        &target,
                        &status,
                        failure.is_some() || notice.is_some(),
                    )
                }
                if let Some(d) = &dialog {
                    d.draw(frame);
                }
            })?;
            dirty = false;
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        dirty = true;
        let key = match event::read()? {
            Event::Key(key) => key,
            Event::Paste(text) => {
                if let Some(panel) = chat.as_mut()
                    && panel.tower_blocked(&f, term.get_frame().area()).is_none()
                {
                    panel.paste(&text);
                }
                continue;
            }
            _ => continue,
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if let Some(panel) = chat.as_mut() {
            if key.code != K::Esc && panel.tower_blocked(&f, term.get_frame().area()).is_some() {
                continue;
            }
            if panel.key(key) {
                if let Some(id) = panel.confirmed_thread()
                    && state.remember_thread(panel.agent_uid(), id).is_err()
                {
                    notice = Some("Could not save chat selection");
                }
                chat = None;
            }
            continue;
        }
        let connected = enrolled && v.connected == Some(true) && failure.is_none();
        if let Some(d) = &mut dialog {
            let current = if connected {
                f.agent(&v.selected)
            } else {
                None
            };
            if key.kind == KeyEventKind::Press
                && d.key(key.code, current, &chat_target, term.get_frame().area())
            {
                dialog = None;
            }
            continue;
        }
        notice = None;
        match key.code {
            K::Char('S') if key.kind == KeyEventKind::Press => v.toggle_suspended(&f),
            K::Char('s' | 'u' | 'R' | 'w' | 'm')
                if v.page != Page::Runs && f.agent(&v.selected).is_some_and(|a| a.retired()) =>
            {
                notice = Some("Retirement is permanent");
            }
            K::Char('s' | 'u' | 'R')
                if v.page != Page::Runs
                    && key.kind == KeyEventKind::Press
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if !connected {
                    notice = Some("Agent management needs a connected Grove identity");
                } else if let Some(a) = f.agent(&v.selected) {
                    if a.state == "Deleting" {
                        notice = Some("Agent is already deleting");
                    } else if key.code == K::Char('u') {
                        dialog = Some(manage::Dialog::resources(a, &chat_target));
                    } else if key.code == K::Char('R') {
                        if a.name == "shepherd" {
                            notice = Some("The root agent cannot retire");
                        } else {
                            dialog = Some(manage::Dialog::retire(a));
                        }
                    } else {
                        dialog = Some(manage::Dialog::new(a));
                    }
                } else {
                    notice = Some("Select an agent first");
                }
            }
            K::Char('w') if v.page != Page::Runs => {
                if !enrolled || v.connected != Some(true) || failure.is_some() {
                    notice = Some("Create subagent needs a connected Grove identity");
                } else if let Some(agent) = f.agent(&v.selected) {
                    chat = Some(chat::Chat::tower(chat::Target {
                        context: chat_target.0.clone(),
                        namespace: chat_target.1.clone(),
                        name: agent.name.clone(),
                        uid: agent.uid.clone(),
                    }));
                } else {
                    notice = Some("Select an agent first");
                }
            }
            K::Char('b') => v.toggle_sidebar(),
            K::Char('z') => v.toggle_cave(&f),
            K::Esc if v.cave => v.toggle_cave(&f),
            K::Char('q') | K::Esc => break,
            K::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
            K::Down | K::Char('j') => v.step(&f, 1),
            K::Up | K::Char('k') => v.step(&f, -1),
            K::Home | K::Char('g') => v.step(&f, isize::MIN),
            K::End | K::Char('G') => v.step(&f, isize::MAX),
            K::Tab | K::Char('c') => v.switch(&f),
            K::Char('1') => v.open(&f, Page::Tree),
            K::Char('2') => v.open(&f, Page::Runs),
            K::Char('3') => v.open(&f, Page::Field),
            K::Char(' ') | K::Enter if v.page == Page::Tree => v.fold(&f, None),
            K::Left | K::Char('h') => v.fold(&f, Some(true)),
            K::Right | K::Char('l') => v.fold(&f, Some(false)),
            K::Char('m') if failure.is_none() && v.page != Page::Runs => {
                if let Some(a) = f.agent(&v.selected) {
                    v.refresh(&f, Some(&a.uid));
                    let target = chat::Target {
                        context: chat_target.0.clone(),
                        namespace: chat_target.1.clone(),
                        name: a.name.clone(),
                        uid: a.uid.clone(),
                    };
                    let session = chat::codex::open(target, identity.route(&a.uid));
                    let mut panel = chat::Chat::open(session);
                    panel.prefer_thread(state.thread(&a.uid));
                    chat = Some(panel);
                }
            }
            K::PageDown if v.page == Page::Runs && !busy && !fleet_changed => {
                if let Some(cursor) = f.next.take() {
                    pages.push(cursor);
                    fleet_changed = true;
                }
            }
            K::PageUp if pages.len() > 1 => {
                pages.pop();
                fleet_changed = true;
            }
            K::Char('r') => {
                if enrolled {
                    restart.send_replace(());
                    v.connected = None;
                }
                pages.truncate(1);
                fleet_changed = true;
            }
            _ => {}
        }
        if v.page == Page::Runs && pages.is_empty() {
            pages.push(String::new());
            fleet_changed = true;
        }
        if v.page != Page::Runs && !pages.is_empty() {
            pages.clear();
            fleet_changed = true;
        }
    }
    if loaded && let Err(error) = state.save(&v, &f) {
        eprintln!("Could not save Grove preferences: {error}");
    }
    Ok(())
}

#[cfg(feature = "proxy")]
mod proxy_cli;
