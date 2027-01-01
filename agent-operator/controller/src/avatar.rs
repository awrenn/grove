use crate::{
    appearance::{resolve, ANNOTATION, FIELDS},
    feedback::Invalid,
    resources::Agent,
    App,
};
use anyhow::{Context, Result};
use kube::{
    api::{Patch, PatchParams},
    ResourceExt,
};
use serde_json::{json, Value};

fn styles(agent: &Agent) -> Value {
    agent
        .annotations()
        .get(ANNOTATION)
        .and_then(|v| serde_json::from_str(v).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn current(agent: &Agent) -> Value {
    let styles = styles(agent);
    let view = |portrait| {
        let selected = resolve(&agent.id(), &styles, portrait);
        let mut result = json!({});
        for (field, value) in FIELDS.into_iter().zip(selected) {
            result[field] = json!(value);
        }
        result
    };
    json!({"avatar":view(false),"portrait":view(true),"overrides":styles})
}

pub async fn update(app: &App, agent: &Agent, input: &Value) -> Result<Value> {
    let next = crate::appearance::edit(styles(agent), input, false).map_err(Invalid::Input)?;
    let annotation = if next == json!({}) {
        None
    } else {
        Some(next.to_string())
    };
    let saved = save(app, agent, ANNOTATION, annotation).await?;
    Ok(current(&saved))
}

pub async fn pin(app: &App, agent: &Agent, input: &Value) -> Result<Value> {
    use crate::appearance::doodle::*;
    use anyhow::ensure;
    ensure!(
        input.as_object().is_some_and(|obj| obj
            .keys()
            .all(|k| matches!(k.as_str(), "action" | "key" | "bitmap"))),
        Invalid::Input("Provide only key and bitmap.")
    );
    let key = input["key"].as_str().unwrap_or_default();
    ensure!(
        valid_key(key),
        Invalid::Input(
            "Use 1 to 20 lowercase ASCII letters, digits or interior hyphens for the key."
        )
    );
    let bitmap = input["bitmap"].as_str().context(Invalid::Input(
        "Provide bitmap as a string with / between rows.",
    ))?;
    let name = format!("{PREFIX}{key}");
    let pins = agent.annotations();
    let value = if bitmap.is_empty() {
        ensure!(
            pins.contains_key(&name),
            Invalid::Input("No drawing has that key. Check get_self for your current pins.")
        );
        None
    } else {
        validate(bitmap).map_err(Invalid::Bitmap)?;
        ensure!(
            pins.contains_key(&name)
                || pins.keys().filter(|k| k.starts_with(PREFIX)).count() < LIMIT,
            Invalid::Input(
                "All three slots are full. Check get_self and reuse a key to replace a drawing."
            )
        );
        Some(bitmap.to_owned())
    };
    let saved = save(app, agent, &name, value).await?;
    Ok(json!({"doodles":collect(saved.annotations().iter())}))
}

async fn save(app: &App, agent: &Agent, key: &str, annotation: Option<String>) -> Result<Agent> {
    // Match the authenticated UID and revision. Never replace the Agent spec.
    let patch = json!({"metadata":{"uid":agent.id(),"resourceVersion":agent.resource_version(),"annotations":{(key):annotation}}});
    let saved = app
        .agents
        .patch(
            &agent.name_any(),
            &PatchParams::default(),
            &Patch::Merge(patch),
        )
        .await?;
    Ok(saved)
}

pub fn render(agent: &Agent, input: &Value) -> Result<Value> {
    let preview = crate::appearance::edit(styles(agent), input, true).map_err(Invalid::Input)?;
    Ok(json!({"preview":crate::appearance::render(&agent.id(),&preview,false)}))
}
