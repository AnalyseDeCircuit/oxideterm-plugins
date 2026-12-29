use crate::model::{Model, hex, row};
use serde_json::{Value, json};
use zeroize::Zeroizing;

pub fn translations() -> Value {
    serde_json::from_str(include_str!("../locales.json")).unwrap()
}
fn field(kind: &str, id: &str, label: &str, value: impl Into<Value>) -> Value {
    json!({"kind":kind,"id":id,"label":format!("@mqtt.{label}"),"value":value.into()})
}
fn search_field(id: &str, placeholder: &str, value: &str) -> Value {
    json!({"kind":"searchBar","id":id,"placeholder":format!("@mqtt.{placeholder}"),"value":value})
}
fn button(id: &str, label: &str, icon: &str, variant: &str, disabled: bool) -> Value {
    json!({"kind":"button","id":id,"label":format!("@mqtt.{label}"),"icon":icon,"variant":variant,"disabled":disabled})
}
fn select(id: &str, label: &str, value: &str, choices: &[(&str, &str)]) -> Value {
    json!({"kind":"select","id":id,"label":format!("@mqtt.{label}"),"value":value,
        "options":choices.iter().map(|(value,label)|json!({"value":value,"label":label})).collect::<Vec<_>>()})
}
fn qos(id: &str, value: u8) -> Value {
    select(
        id,
        "qos",
        &value.to_string(),
        &[("0", "0"), ("1", "1"), ("2", "2")],
    )
}

pub fn schema(model: &Model) -> Value {
    let rows = model.visible();
    let selected = model.selected_message();
    let detail = Zeroizing::new(
        selected
            .map(|m| match model.detail_format.as_str() {
                "hex" => hex(&m.body),
                "json" => serde_json::from_slice::<Value>(&m.body)
                    .and_then(|mut v| {
                        let result = serde_json::to_string_pretty(&v);
                        crate::protocol::erase(&mut v);
                        result
                    })
                    .unwrap_or_else(|_| String::from_utf8_lossy(&m.body).into_owned()),
                _ => String::from_utf8_lossy(&m.body).into_owned(),
            })
            .unwrap_or_default(),
    );
    let detail_language = (model.detail_format == "json").then_some("json");
    let publish_language = (model.encoding == "json").then_some("json");
    let mut toolbar_items = vec![
        json!({"kind":"statusBadge","size":"small","label":format!("@mqtt.{}",model.status),"tone":if model.status=="connected" {"success"}else{"warning"}}),
        json!({"kind":"keyValue","label":"@mqtt.received","value":model.received}),
        json!({"kind":"keyValue","label":"@mqtt.published","value":model.sent}),
        json!({"kind":"keyValue","label":"@mqtt.evicted","value":model.evicted}),
        json!({"kind":"spacer"}),
        json!({"kind":"tabs","id":"page","value":model.page,"options":[{"label":"@mqtt.messages","value":"messages"},{"label":"@mqtt.subscriptions","value":"subscriptions"}]}),
    ];
    if model.status != "connected" {
        toolbar_items.push(button("retry", "retry", "refresh-cw", "outline", false));
    }
    let mut session_controls = vec![json!({"kind":"toolbar","children":toolbar_items})];
    if let Some(notice) = model.notice {
        session_controls
            .push(json!({"kind":"alert","tone":"warning","text":format!("@mqtt.{notice}")}));
    }
    let mut schema = json!({"componentVersion":1,"kind":"form","title":"MQTT","translations":translations(),"sections":[
        {"id":"session","controls":session_controls},
        {"id":"subscriptions","controls":[
            {"kind":"card","variant":"panel","label":"@mqtt.subscriptions","children":[
                {"kind":"row","children":[
                    field("text","filter","topic_filter",model.subscription.as_str()),
                    qos("qos",model.sub_qos),
                    button("subscribe","subscribe","plus","default",model.status!="connected")
                ]},
                {"kind":"table","id":"list","size":"default","selectable":true,"rowKey":"id","value":model.selected_subscription,
                 "columnDefs":[
                     {"key":"topic","label":"@mqtt.topic","style":"mono"},
                     {"key":"qos","label":"QoS","style":"narrow","width":72,"align":"center"}
                 ],
                 "rows":model.subscriptions.iter().map(|(topic,qos)|json!({"id":topic,"topic":topic,"qos":qos})).collect::<Vec<_>>()},
                {"kind":"row","children":[
                    {"kind":"spacer"},
                    button("unsubscribe","unsubscribe","trash-2","outline",model.selected_subscription.is_empty() || model.status!="connected")
                ]}
            ]}
        ]},
        {"id":"messages","controls":[
            {"kind":"split","direction":"horizontal","ratio":0.56,"children":[
                {"kind":"card","variant":"panel","label":"@mqtt.messages","description":"@mqtt.buffer_hint","children":[
                    {"kind":"row","children":[
                        search_field("topic_filter","topic_filter",model.topic_filter.as_str()),
                        search_field("keyword","keyword",model.keyword.as_str()),
                        button("pause",if model.paused.is_some(){"resume"}else{"pause"},if model.paused.is_some(){"play"}else{"pause"},"outline",false),
                        button("clear","clear","trash-2","ghost",false)
                    ]},
                    {"kind":"table","id":"list","size":"large","rowKey":"id","selectable":true,"value":model.selected,
                     "columnDefs":[
                         {"key":"direction","label":"↔","style":"narrow","width":44,"align":"center"},
                         {"key":"time","label":"@mqtt.time","style":"mono","width":88},
                         {"key":"topic","label":"@mqtt.topic","style":"mono"},
                         {"key":"preview","label":"@mqtt.payload","style":"primary"}
                     ],
                     "rows":rows.into_iter().map(row).collect::<Vec<_>>()}
                ]},
                {"kind":"card","variant":"inspector","label":"@mqtt.payload","children":[
                    {"kind":"row","children":[
                        {"kind":"statusBadge","size":"small","label":selected.map(|m|format!("@mqtt.{}",m.status)).unwrap_or_else(||"—".into())},
                        {"kind":"keyValue","label":"QoS","value":selected.map(|m|m.qos)},
                        {"kind":"keyValue","label":"@mqtt.retain","value":selected.map(|m|m.retain)},
                        {"kind":"spacer"},
                        select("format","format",&model.detail_format,&[("text","@mqtt.text"),("json","JSON"),("hex","Hex")]),
                        button("reuse","reuse","copy","outline",selected.is_none())
                    ]},
                    {"kind":"keyValue","label":"@mqtt.topic","value":selected.map(|m|m.topic.as_str()).unwrap_or("—")},
                    {"kind":"codeEditor","id":"details","disabled":true,"lineNumbers":true,"size":"default","language":detail_language,"value":detail.as_str()}
                ]}
            ]}
        ]},
        {"id":"publish","controls":[
            {"kind":"card","variant":"panel","label":"@mqtt.publish","children":[
                {"kind":"row","children":[
                    field("text","topic","topic",model.publish_topic.as_str()),
                    qos("qos",model.publish_qos),
                    select("encoding","format",&model.encoding,&[("text","@mqtt.text"),("json","JSON"),("hex","Hex")]),
                    field("switch","retain","retain",model.retain)
                ]},
                {"kind":"codeEditor","id":"body","label":"@mqtt.payload","lineNumbers":true,"size":"small","language":publish_language,"value":model.body.as_str()},
                {"kind":"row","children":[
                    {"kind":"spacer"},
                    button("send","publish","send","default",model.status!="connected")
                ]}
            ]}
        ]}
    ]});
    schema["sections"]
        .as_array_mut()
        .unwrap()
        .retain_mut(|section| {
            let keep = section["id"] == "session"
                || if model.page == "subscriptions" {
                    section["id"] == "subscriptions"
                } else {
                    section["id"] != "subscriptions"
                };
            if !keep {
                crate::protocol::erase(section);
            }
            keep
        });
    // Input events already update the host's draft. Echoing them in asynchronous
    // snapshots would replace newer typing and IME composition with stale text.
    fn seed(controls: &mut Value, section: &str, sources: &Value) {
        if let Some(controls) = controls.as_array_mut() {
            for control in controls {
                let key = format!("{section}/{}", control["id"].as_str().unwrap_or(""));
                if let Some(value) = sources.get(&key) {
                    crate::protocol::erase(&mut control["value"]);
                    control["value"] = value.clone();
                }
                if let Some(children) = control.get_mut("children") {
                    seed(children, section, sources);
                }
            }
        }
    }
    for section in schema["sections"].as_array_mut().unwrap() {
        let id = section["id"].as_str().unwrap().to_owned();
        seed(&mut section["controls"], &id, &model.input_sources);
    }
    protect_literal_values(&mut schema);
    schema
}

fn protect_literal_values(schema: &mut Value) {
    // The host translates matching strings recursively. Keep broker content and
    // drafts literal by giving only presentation labels a collision-free namespace.
    fn uses_prefix(value: &Value, prefix: &str) -> bool {
        match value {
            Value::String(s) => s.starts_with(prefix),
            Value::Array(items) => items.iter().any(|v| uses_prefix(v, prefix)),
            Value::Object(items) => items.values().any(|v| uses_prefix(v, prefix)),
            _ => false,
        }
    }
    let mut prefix = "ui.".to_string();
    while uses_prefix(schema, &format!("@{prefix}")) {
        prefix.insert(0, '_');
    }
    fn labels(value: &mut Value, prefix: &str) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|v| labels(v, prefix)),
            Value::Object(items) => {
                for (key, value) in items {
                    if matches!(
                        key.as_str(),
                        "label" | "title" | "description" | "text" | "placeholder"
                    ) {
                        if let Some(text) = value.as_str().filter(|s| s.starts_with("@mqtt.")) {
                            *value = Value::String(format!("@{prefix}{}", &text[1..]));
                        }
                    }
                    labels(value, prefix);
                }
            }
            _ => (),
        }
    }
    labels(&mut schema["sections"], &prefix);
    for dictionary in schema["translations"].as_object_mut().unwrap().values_mut() {
        let old = std::mem::take(dictionary.as_object_mut().unwrap());
        *dictionary = Value::Object(
            old.into_iter()
                .map(|(key, value)| (format!("{prefix}{key}"), value))
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_views_preserve_host_drafts_and_literal_payloads() {
        let mut model = Model::default();
        model.body = Zeroizing::new("newer local draft".into());
        model.selected = model.record(
            "device/state".into(),
            b"@ui.mqtt.text".to_vec(),
            1,
            false,
            true,
        );
        let view = schema(&model);
        let publisher_card = &view["sections"][2]["controls"][0]["children"];
        assert_eq!(
            publisher_card[1]["value"], "",
            "input echoes must not replace the host draft"
        );
        let split_panes = &view["sections"][1]["controls"][0]["children"];
        let message_list = &split_panes[0]["children"][1];
        let inspector = &split_panes[1]["children"];
        assert_eq!(message_list["rows"][0]["preview"], "@ui.mqtt.text");
        assert_eq!(inspector[2]["value"], "@ui.mqtt.text");
        for dictionary in view["translations"].as_object().unwrap().values() {
            assert!(dictionary.get("ui.mqtt.text").is_none());
            assert!(dictionary.get("_ui.mqtt.text").is_some());
        }
        model.restore_publisher_sources();
        assert_eq!(
            schema(&model)["sections"][2]["controls"][0]["children"][1]["value"],
            "newer local draft"
        );
    }
}
