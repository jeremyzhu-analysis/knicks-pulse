//! The API's contract as an OpenAPI 3.1 document, for clients in other
//! languages. The schemas come from the structs the server serializes;
//! `cargo test` writes the document to `openapi.json`.

use schemars::JsonSchema;
use schemars::generate::{SchemaGenerator, SchemaSettings};
use serde_json::{Value, json};

use crate::api::{GameDetail, PlayerDetail, Report, SyncOutcome, SyncStatus};
use crate::report::compute::ShotMap;

/// The plain-text answer of an error status.
fn message(description: &str) -> Value {
    json!({
        "description": description,
        "content": { "text/plain": { "schema": { "type": "string" } } },
    })
}

/// A `GET` route that answers one JSON document. No route takes a query
/// string or a body.
fn get<T: JsonSchema>(
    generator: &mut SchemaGenerator,
    summary: &str,
    takes_id: bool,
    not_found: Option<&str>,
) -> Value {
    let mut responses = json!({
        "200": {
            "description": "The document.",
            "content": { "application/json": { "schema": generator.subschema_for::<T>() } },
        },
        "429": message("Too many requests from this address in a minute."),
        "500": message("The server failed."),
    });
    if let Some(description) = not_found {
        responses["404"] = message(description);
    }
    let mut operation = json!({ "summary": summary, "responses": responses });
    if takes_id {
        operation["parameters"] = json!([{
            "name": "id",
            "in": "path",
            "required": true,
            "schema": { "type": "string", "pattern": "^[0-9]{1,20}$" },
        }]);
    }
    operation
}

/// Marks every property of every object as required: the server writes each
/// field of a struct, an `Option` as null, while schemars takes an `Option`
/// for a field that may be left out.
fn require_all(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            if let Some(Value::Object(properties)) = object.get("properties") {
                let names: Vec<Value> = properties.keys().cloned().map(Value::String).collect();
                object.insert("required".into(), Value::Array(names));
            }
            object.values_mut().for_each(require_all);
        }
        Value::Array(items) => items.iter_mut().for_each(require_all),
        _ => {}
    }
}

pub fn document() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|settings| settings.definitions_path = "/components/schemas".into())
        .into_generator();
    let g = &mut generator;
    let report = get::<Report>(g, "The report.", false, None);
    let shots = get::<Vec<ShotMap>>(g, "Every player's shot map.", false, None);
    let game = get::<GameDetail>(g, "One game.", true, Some("No stored game has this id."));
    let player = get::<PlayerDetail>(g, "One player.", true, Some("No player has this id."));
    let status = get::<SyncStatus>(g, "When the last sync finished.", false, None);
    let start = json!({
        "summary": "Starts a sync unless one is running. Takes no body.",
        "security": [{ "syncSecret": [] }],
        "responses": {
            "200": {
                "description": "What the sync did.",
                "content": { "application/json": { "schema": g.subschema_for::<SyncOutcome>() } },
            },
            "400": message("The request has a body."),
            "401": message("The sync secret is missing or wrong."),
            "403": message("The request comes from another site's page, or the server has no sync secret."),
            "413": message("The body is over 1 KiB."),
            "429": message("More than 5 attempts from this address in a minute."),
            "500": message("The server failed."),
        },
    });
    let mut schemas = Value::Object(generator.take_definitions(true));
    require_all(&mut schemas);
    json!({
        "openapi": "3.1.0",
        "info": { "title": "Knicks game to game", "version": env!("CARGO_PKG_VERSION") },
        "paths": {
            "/api/report": { "get": report },
            "/api/shots": { "get": shots },
            "/api/games/{id}": { "get": game },
            "/api/players/{id}": { "get": player },
            "/api/sync": { "get": status, "post": start },
        },
        "components": {
            "schemas": schemas,
            "securitySchemes": { "syncSecret": { "type": "http", "scheme": "bearer" } },
        },
    })
}

#[test]
fn writes_the_contract() {
    let document = document();
    let schemas = document["components"]["schemas"].as_object().unwrap();
    // Every reference must name a schema the document holds.
    let text = serde_json::to_string_pretty(&document).unwrap();
    for reference in text.split("\"#/components/schemas/").skip(1) {
        let name = reference.split('"').next().unwrap();
        assert!(schemas.contains_key(name), "{name}");
    }
    for name in [
        "Report",
        "GameDetail",
        "PlayerDetail",
        "ShotMap",
        "SyncOutcome",
    ] {
        assert!(schemas.contains_key(name), "{name}");
    }
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/openapi.json");
    std::fs::write(path, text + "\n").unwrap();
}
