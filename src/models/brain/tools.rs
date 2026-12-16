//! Only complete function calls become control updates. No partial text or
//! provider-supplied sequence number can execute a desktop action.
use std::time::Duration;

use serde_json::{Value, json};

use super::{BrainEvent, Ctx, ModelError, transport::invalid_response};
use crate::{
    control::{Action, Envelope, Update},
    desktop::NormPoint,
    models::Target,
};

pub(super) fn declarations() -> Vec<Value> {
    declarations_with_targets(true)
}

pub(super) fn declarations_with_targets(allow_queries: bool) -> Vec<Value> {
    let coordinate = json!({"type":"number", "minimum":0, "maximum":1});
    let point =
        json!({"type":"object","properties":{"x":coordinate,"y":coordinate},"required":["x","y"]});
    let target = if allow_queries {
        json!({"type":"object","description":"Supply either a query or a point normalized to [0,1].",
        "properties":{"query":{"type":"string"},"point":point}})
    } else {
        json!({"type":"object", "properties":{"point":point}, "required":["point"], "additionalProperties":false})
    };
    let string = json!({"type":"string"});
    let rect = json!({
        "type":"object",
        "properties":{
            "x":{"type":"integer"}, "y":{"type":"integer"},
            "width":{"type":"integer","minimum":1}, "height":{"type":"integer","minimum":1}
        },
        "required":["x","y","width","height"]
    });
    let function = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name":name,"description":description,"parameters":{
            "type":"object","properties":properties,"required":required
        }})
    };
    vec![
        function(
            "move",
            "Move the pointer",
            json!({"target":target}),
            &["target"],
        ),
        function(
            "click",
            "Click a target",
            json!({"target":target,
            "button":{"type":"string","enum":["left","middle","right"]},"count":{"type":"integer","minimum":1}}),
            &["target"],
        ),
        function(
            "drag",
            "Drag between targets",
            json!({"from":target,"to":target}),
            &["from", "to"],
        ),
        function(
            "scroll",
            "Scroll at a target",
            json!({"target":target,"delta":{"type":"integer"}}),
            &["target", "delta"],
        ),
        function(
            "key",
            "Press a key chord",
            json!({"chord":{"type":"array","items":string}}),
            &["chord"],
        ),
        function("text", "Type text", json!({"text":string}), &["text"]),
        function(
            "inspect",
            "Inspect the screen or target",
            json!({"target":target}),
            &[],
        ),
        function(
            "wait",
            "Wait for a duration",
            json!({"ms":{"type":"integer"}}),
            &["ms"],
        ),
        function("stop", "Stop the task", json!({}), &[]),
        function(
            "circle",
            "Circle a normalized point",
            json!({"center":point,"radius_px":{"type":"number"}}),
            &["center", "radius_px"],
        ),
        function(
            "box",
            "Outline a rectangle in desktop pixels",
            json!({"bounds":rect}),
            &["bounds"],
        ),
        function(
            "arrow",
            "Draw an arrow between normalized points",
            json!({"from":point,"to":point}),
            &["from", "to"],
        ),
        function(
            "label",
            "Label a normalized point",
            json!({"at":point,"text":string}),
            &["at", "text"],
        ),
        function("clear", "Clear the annotations", json!({}), &[]),
        function(
            "semantic_action",
            "Request an operating system action",
            json!({
                "intent":string, "target":string, "expected_effect":string
            }),
            &["intent", "target", "expected_effect"],
        ),
    ]
}

pub(super) fn update(name: &str, mut args: Value) -> Result<Update, ModelError> {
    let fields = args.as_object_mut().ok_or_else(invalid_response)?;
    let action = match name {
        "semantic_action" => {
            return serde_json::from_value(json!({"semantic_action":args}))
                .map_err(|_| invalid_response());
        }
        "text" => Action::Text(args["text"].as_str().ok_or_else(invalid_response)?.into()),
        "wait" => Action::Wait(Duration::from_millis(
            args["ms"].as_u64().ok_or_else(invalid_response)?,
        )),
        "stop" => Action::Stop,
        "clear" => Action::Clear,
        "click" | "move" | "drag" | "scroll" | "key" | "inspect" | "circle" | "box" | "arrow"
        | "label" => {
            if name == "click" {
                fields.entry("button").or_insert(json!("left"));
                fields.entry("count").or_insert(json!(1));
            }
            serde_json::from_value(json!({(name):args})).map_err(|_| invalid_response())?
        }
        _ => return Err(ModelError::Protocol("Unknown desktop tool".into())),
    };
    validated(Update::Ready(action))
}

pub fn valid_point(p: NormPoint) -> bool {
    (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y)
}

fn valid_target(target: &Target) -> bool {
    match target {
        Target::Point(p) => valid_point(*p),
        Target::Query(query) => !query.trim().is_empty(),
    }
}

/// A syntactically valid JSON number can still be outside desktop space.
pub fn validated(update: Update) -> Result<Update, ModelError> {
    let Update::Ready(action) = &update else {
        return Ok(update);
    };
    let valid = match action {
        Action::Click { target, count, .. } => *count > 0 && valid_target(target),
        Action::Move { target } | Action::Scroll { target, .. } => valid_target(target),
        Action::Drag { from, to } => valid_target(from) && valid_target(to),
        Action::Inspect { target } => target.as_ref().is_none_or(valid_target),
        Action::Key { chord } => !chord.is_empty() && chord.iter().all(|k| !k.is_empty()),
        Action::Circle { center, radius_px } => valid_point(*center) && *radius_px > 0.0,
        Action::Box { bounds } => bounds.width > 0 && bounds.height > 0,
        Action::Arrow { from, to } => valid_point(*from) && valid_point(*to),
        Action::Label { at, .. } => valid_point(*at),
        Action::Text(_) | Action::Wait(_) | Action::Stop | Action::Clear => true,
    };
    if valid {
        Ok(update)
    } else {
        Err(ModelError::Protocol("Invalid desktop action".into()))
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct Scene {
    pub observation_id: Option<u64>,
    pub revision: u64,
}

impl Scene {
    pub fn event(self, ctx: &Ctx, seq: &mut u64, command_id: String, update: Update) -> BrainEvent {
        *seq += 1;
        BrainEvent::Update {
            envelope: Envelope {
                session_id: ctx.session_id.clone(),
                generation_id: ctx.generation_id,
                seq: *seq,
                command_id,
                observation_id: self.observation_id,
                scene_revision: self.revision,
            },
            update,
        }
    }
}
