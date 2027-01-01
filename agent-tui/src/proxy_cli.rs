use super::*;
use chat::codex::{self, Route};
use grove_proxy_cli::{HELP, Invitation};

pub fn run(context: Option<String>, ns: &str, args: Vec<String>) -> Result<()> {
    match args.first().map(String::as_str) {
        None | Some("--help" | "-h") => {
            println!("{HELP}");
            Ok(())
        }
        Some("join") => {
            anyhow::ensure!((2..=3).contains(&args.len()), HELP);
            let i: Invitation = serde_json::from_slice(&std::fs::read(&args[1])?)?;
            i.destination()?;
            let mode = args.get(2).map(String::as_str).unwrap_or("--chat");
            join(i, mode)
        }
        _ => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                grove_proxy_cli::admin(
                    events::kube_client(&resolve_context(context)?).await?,
                    ns,
                    &args,
                )
                .await
            }),
    }
}

// A guest gets one chat viewport, with no fleet discovery, event stream or mailbox.
fn join(i: Invitation, mode: &str) -> Result<()> {
    let target = chat::Target {
        context: String::new(),
        namespace: String::new(),
        name: i.agent.clone(),
        uid: i.uid.clone(),
    };
    let route = Route::Published(i);
    let opts = codex::Options::default();
    match mode {
        "--codex" => codex::launch("", "", &target.name, &target.uid, &route, &opts),
        "--check" => codex::check("", "", &target.name, &target.uid, &route),
        "--chat" => {
            anyhow::ensure!(io::stdout().is_terminal(), "Chat requires a terminal");
            let mut panel = chat::Chat::open(codex::open_thread(target, route, opts));
            let mut term = ratatui::init();
            let result = viewport(&mut term, &mut panel);
            ratatui::restore();
            result
        }
        _ => bail!(HELP),
    }
}
fn viewport(term: &mut DefaultTerminal, panel: &mut chat::Chat) -> Result<()> {
    let fleet = Fleet::default();
    loop {
        panel.tick();
        term.draw(|frame| {
            let mut area = frame.area();
            area.height = area.height.saturating_sub(1);
            panel.draw(frame, area, &fleet);
        })?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
            && panel.key(key)
        {
            return Ok(());
        }
    }
}

pub fn plugin(context: Option<String>, ns: &str, args: Vec<String>) -> Result<()> {
    use grove_proxy_cli::ssh::{Probe, USAGE};
    if args.is_empty()
        || args
            .last()
            .is_some_and(|a| matches!(a.as_str(), "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    let probe = Probe::parse(&args)?;
    let ctx = resolve_context(context)?;
    let uid = Fleet::resolve(&ctx, ns, probe.agent)?;
    let output = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (_tunnel, io, _) =
                grove::connect::open(&ctx, ns, probe.agent, &uid, probe.service).await?;
            probe.inspect(io).await
        })?;
    if probe.trust {
        #[cfg(unix)]
        return grove_proxy_cli::ssh::trust(&probe, &ctx, ns, &output);
        #[cfg(not(unix))]
        bail!("ssh-trust requires Unix OpenSSH");
    }
    println!("{output}");
    Ok(())
}
