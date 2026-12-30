//! Шаблоны модулей дают манифест, который принимают агент и сервер.

use homectl_manifest::{Channel, Input, Manifest};

macro_rules! load {
    ($name:literal) => {
        load(
            $name,
            include_str!(concat!(
                "../../../modules/",
                $name,
                "/manifest.template.json"
            )),
        )
    };
}

fn load(name: &str, template: &str) -> Manifest {
    let mut json: serde_json::Value = serde_json::from_str(template).unwrap();
    json["version"] = "0.1.0".into();
    json["target"] = "x86_64-unknown-linux-musl".into();
    json["size"] = 1.into();
    json["sha256"] = "0".repeat(64).into();
    let m = Manifest::parse(&serde_json::to_vec(&json).unwrap()).unwrap();
    assert_eq!(m.name, name);
    assert!(m.actions.iter().all(|a| a.channel == Channel::Main));
    m
}

#[test]
fn templates_are_valid() {
    let safe = |m: &Manifest| -> Vec<String> {
        let actions = m.actions.iter().filter(|a| !a.dangerous);
        actions.map(|a| a.name.clone()).collect()
    };
    let exec = load!("exec");
    assert!(safe(&exec).is_empty());
    assert!(exec.action("shell").unwrap().interactive);
    let files = load!("files");
    assert_eq!(safe(&files), ["list", "stat"]);
    let write = files.action("write").unwrap();
    assert_eq!(write.input, Some(Input::File));
    assert_eq!(safe(&load!("processes")), ["list"]);
    assert_eq!(safe(&load!("screenshot")), ["list"]);
    let template = include_str!("../../cli/manifest.template.json");
    let assistant = load("assistant", template);
    assert!(safe(&assistant).is_empty());
    let connect = assistant.action("connect").unwrap();
    let secret = connect.args.iter().filter(|a| a.secret);
    assert_eq!(
        secret.map(|a| a.name.as_str()).collect::<Vec<_>>(),
        ["code"]
    );
    let screen = load!("screen");
    assert_eq!(safe(&screen), ["info"]);
    let interactive = screen.actions.iter().filter(|a| a.interactive);
    let interactive: Vec<_> = interactive.map(|a| a.name.as_str()).collect();
    assert_eq!(interactive, ["view", "control"]);
}
