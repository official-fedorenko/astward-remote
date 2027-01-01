//! Ненастоящий телефон для проверки панели без телефона.
//! `phone КАТАЛОГ СТРОКА КАРТИНКА.jpg КАРТИНКА.jpg`: экран 540×1200, каждое касание меняет картинку.

use homectl_android::phone::{App, Described, Facts, Info};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

const SIZE: [u32; 2] = [540, 1200];

fn described(template: &str) -> Described {
    let mut m: Value = serde_json::from_str(template).unwrap();
    m["version"] = "0.3.0".into();
    m["target"] = homectl_manifest::host_target().into();
    m["size"] = 1.into();
    m["sha256"] = "0".repeat(64).into();
    Described {
        manifest: m.to_string(),
        signature: String::new(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, dir, line, one, two] = &args[..] else {
        panic!("нужны КАТАЛОГ СТРОКА КАРТИНКА КАРТИНКА");
    };
    let pictures = [one, two].map(|p| std::fs::read(p).unwrap());
    std::fs::create_dir_all(format!("{dir}/storage/DCIM")).unwrap();
    let app = App::open(dir.as_ref()).unwrap();
    let modules = [
        ("phone", include_str!("../manifests/phone.json")),
        ("screen", include_str!("../manifests/screen.json")),
        (
            "files",
            include_str!("../../../modules/files/manifest.template.json"),
        ),
    ];
    let info = Info {
        name: "Пробный телефон".into(),
        android: "16".into(),
        app: "0.3.0".into(),
        modules: modules.map(|(n, t)| (n.into(), described(t))).into(),
        storage: format!("{dir}/storage"),
    };
    app.connect(info, line).unwrap();
    app.facts(Facts {
        battery: Some(81),
        temperature: Some(29.5),
        charging: Some(true),
        network: Some("wifi".into()),
    });
    let touches = AtomicUsize::new(0);
    let shown = AtomicUsize::new(usize::MAX);
    let work = || loop {
        let Some(ask) = app.gate().take(std::time::Duration::from_secs(60)) else {
            continue;
        };
        let ask: Value = serde_json::from_str(&ask).unwrap();
        let what = ask["do"].as_str().unwrap();
        let mut blob = Vec::new();
        if what != "shot" {
            println!("{what} {}", ask["args"]);
        }
        let ok = match what {
            "shot" => {
                let now = touches.load(Ordering::Relaxed);
                let changed = shown.swap(now, Ordering::Relaxed) != now;
                let whole = ask["args"]["whole"] == true || changed;
                let place = whole.then_some([0, 0, SIZE[0], SIZE[1]]);
                if whole {
                    blob = pictures[now % 2].clone();
                }
                json!({"real": [1080, 2400], "size": SIZE, "place": place})
            }
            "touch" => {
                touches.fetch_add(1, Ordering::Relaxed);
                json!({})
            }
            "more" => json!({"model": "Xiaomi 25062RN2DY", "screen_on": true, "locked": false,
                "storage_free": 61_000_000_000u64, "storage_total": 128_000_000_000u64,
                "allowed": {"files": true, "screen": true, "notifications": false, "location": true}}),
            "apps" => json!({"cut": false, "apps": [
                {"package": "com.android.settings", "name": "Настройки"},
                {"package": "org.telegram.messenger", "name": "Telegram"}]}),
            "notifications" => json!({"cut": false, "notifications": [
                {"key": "1", "app": "Telegram", "title": "Мама", "text": "Позвони, когда будешь дома",
                 "at": 1_798_815_600, "clearable": true}]}),
            "locate" => {
                json!({"latitude": 54.6872, "longitude": 25.2797, "accuracy_m": 14, "age_s": 2})
            }
            _ => json!({}),
        };
        let id = ask["id"].as_u64().unwrap();
        let reply = json!({ "ok": ok }).to_string();
        app.gate().put(id, reply.as_bytes(), blob);
    };
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(work);
        }
    });
}
