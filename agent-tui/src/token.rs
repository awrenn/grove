//! One enrolled-device flow for every service, including sleeping agents.
use super::*;
const USAGE: &str = "grove connect AGENT --service NAME | grove token AGENT [--service NAME] [--json] | grove {rotate-key|revoke-key|revoke-token} AGENT [ID]";
pub fn run(ctx: &str, ns: &str, op: &str, args: Vec<String>) -> Result<()> {
    let mut args = args.into_iter();
    let name = args.next().context(USAGE)?;
    if matches!(name.as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let mut service = None;
    let mut json = false;
    let mut id = None;
    parse_options(op, &mut args, &mut service, &mut json, &mut id)?;
    if op == "connect" {
        anyhow::ensure!(service.is_some() && !json, USAGE);
    }
    let uid = Fleet::resolve(ctx, ns, &name)?;
    let service = service.as_deref().unwrap_or("app");
    if op == "connect" {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(grove::connect::stdio(ctx, ns, &name, &uid, service));
    }
    let request = serde_json::json!({
        "identity":"agent", "action":op, "name":name, "uid":uid,
        "service":service,"id":id
    });
    let reply = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pods = events::operator_connection(ctx, ns).await?;
            chat::identity_rpc(&pods, request).await
        })?;
    anyhow::ensure!(reply["agent"] == uid, "wrong agent or request denied");
    if op == "token" {
        anyhow::ensure!(reply["service"] == service, "wrong service");
        let token = reply["token"].as_str().context("missing token")?;
        if !json {
            println!("{token}");
            return Ok(());
        }
    }
    println!("{reply}");
    Ok(())
}
fn parse_options(
    op: &str,
    args: &mut impl Iterator<Item = String>,
    service: &mut Option<String>,
    json: &mut bool,
    id: &mut Option<String>,
) -> Result<()> {
    if matches!(op, "token" | "connect") {
        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--service" if service.is_none() => *service = Some(args.next().context(USAGE)?),
                "--json" => *json = true,
                _ => bail!(USAGE),
            }
        }
    } else {
        if op != "rotate-key" {
            *id = Some(args.next().context(USAGE)?);
        }
        anyhow::ensure!(args.next().is_none(), USAGE);
    }
    Ok(())
}
