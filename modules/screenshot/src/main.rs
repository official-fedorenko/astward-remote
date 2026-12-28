//! Модуль `screenshot`: снимок экрана в PNG или JPEG.

mod encode;
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(not(windows), path = "x11.rs")]
mod screen;

use homectl_module_sdk::{json, run, Done, Fail, Inputs, Out, Task, Value};

/// Больше двух мониторов 8K: защита от нелепых размеров, а не от настоящих экранов.
const MAX_PIXELS: u64 = 80_000_000;

#[derive(Debug, Clone, PartialEq)]
struct Display {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    primary: bool,
}

/// Строки подряд, по три байта на точку.
struct Image {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

fn main() {
    run(handle)
}

fn handle(task: Task, input: Inputs, out: &Out) -> Result<Done, Fail> {
    match task.action.as_str() {
        "list" => {
            let all = screen::Screen::open()?.displays()?;
            let rows: Vec<Value> = (1..)
                .zip(&all)
                .map(|(n, d)| {
                    json!({"display": n, "name": d.name, "x": d.x, "y": d.y,
                           "width": d.width, "height": d.height, "primary": d.primary})
                })
                .collect();
            Ok(Done::result(json!({ "displays": rows })))
        }
        "capture" => capture(&Options::parse(&task.args)?, &input, out),
        other => Err(Fail::unknown_action(other)),
    }
}

#[derive(Debug, PartialEq)]
struct Options {
    display: Option<usize>,
    /// Качество JPEG; `None` означает PNG.
    jpeg: Option<u8>,
}

impl Options {
    fn parse(args: &Value) -> Result<Self, Fail> {
        let int = |name: &str| match args.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| Fail::bad_args(name)),
        };
        let display = int("display")?.map(|n| n.min(u32::MAX.into()) as usize);
        let quality = match int("quality")? {
            None => 80,
            Some(q @ 1..=100) => q as u8,
            Some(_) => return Err(Fail::bad_args("quality: от 1 до 100")),
        };
        let jpeg = match args.get("format") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s == "png" => None,
            Some(Value::String(s)) if s == "jpeg" || s == "jpg" => Some(quality),
            Some(_) => return Err(Fail::bad_args("format: png или jpeg")),
        };
        Ok(Self { display, jpeg })
    }
}

fn capture(options: &Options, input: &Inputs, out: &Out) -> Result<Done, Fail> {
    let screen = screen::Screen::open()?;
    let area = choose(&screen.displays()?, options.display)?;
    if u64::from(area.width) * u64::from(area.height) > MAX_PIXELS {
        return Err(Fail::internal("экран слишком большой"));
    }
    let image = screen.grab(&area)?;
    // Выключенный или закрытый от захвата экран система отдаёт сплошным чёрным.
    if image.rgb.iter().all(|&b| b == 0) {
        return Err(Fail::new(
            "black_screen",
            "система отдала полностью чёрный экран: он выключен или закрыт от захвата",
        ));
    }
    let (data, name) = match options.jpeg {
        Some(quality) => (encode::jpeg(&image, quality)?, "screenshot.jpg"),
        None => (encode::png(&image), "screenshot.png"),
    };
    out.event(
        "artifact",
        json!({"stream": 3, "name": name, "size": data.len()}),
    )?;
    for part in data.chunks(homectl_module_sdk::MAX_DATA) {
        if input.cancelled() {
            return Err(Fail::internal("отменено"));
        }
        out.data(3, part)?;
    }
    out.eof(3)?;
    Ok(Done::result(
        json!({"width": image.width, "height": image.height, "size": data.len()}),
    ))
}

/// `None`: основной монитор, `0`: прямоугольник вокруг всех.
fn choose(all: &[Display], number: Option<usize>) -> Result<Display, Fail> {
    let first = all
        .first()
        .ok_or_else(|| Fail::new("no_display", "мониторов нет"))?;
    match number {
        None => Ok(all.iter().find(|d| d.primary).unwrap_or(first).clone()),
        Some(0) => {
            let right = |d: &Display| i64::from(d.x) + i64::from(d.width);
            let bottom = |d: &Display| i64::from(d.y) + i64::from(d.height);
            let (mut x, mut y, mut r, mut b) = (first.x, first.y, right(first), bottom(first));
            for d in all {
                (x, y) = (x.min(d.x), y.min(d.y));
                (r, b) = (r.max(right(d)), b.max(bottom(d)));
            }
            Ok(Display {
                name: String::new(),
                x,
                y,
                width: (r - i64::from(x)) as u32,
                height: (b - i64::from(y)) as u32,
                primary: false,
            })
        }
        Some(n) => all
            .get(n - 1)
            .cloned()
            .ok_or_else(|| Fail::bad_args(format!("монитора {n} нет, их {}", all.len()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(x: i32, y: i32, width: u32, height: u32, primary: bool) -> Display {
        Display {
            name: String::new(),
            x,
            y,
            width,
            height,
            primary,
        }
    }

    #[test]
    fn choosing() {
        // Второй монитор слева и выше основного: координаты отрицательные.
        let all = [
            display(-2560, -300, 2560, 1440, false),
            display(0, 0, 1920, 1080, true),
        ];
        assert_eq!(choose(&all, None).unwrap(), all[1]);
        assert_eq!(choose(&all, Some(1)).unwrap(), all[0]);
        assert_eq!(choose(&all, Some(3)).unwrap_err().code, "bad_args");
        assert_eq!(
            choose(&all, Some(0)).unwrap(),
            display(-2560, -300, 4480, 1440, false)
        );
        assert_eq!(choose(&[], None).unwrap_err().code, "no_display");
    }

    #[test]
    fn options() {
        let parse = |v: Value| Options::parse(&v);
        let ok = |display, jpeg| Ok(Options { display, jpeg });
        assert_eq!(parse(json!({})), ok(None, None));
        assert_eq!(parse(Value::Null), ok(None, None));
        let v = json!({"display": 2, "format": "jpeg", "quality": 35});
        assert_eq!(parse(v), ok(Some(2), Some(35)));
        assert_eq!(parse(json!({"format": "jpg"})), ok(None, Some(80)));
        for bad in [
            json!({"display": -1}),
            json!({"display": "1"}),
            json!({"format": "bmp"}),
            json!({"format": 1}),
            json!({"quality": 0}),
            json!({"quality": 101}),
        ] {
            assert_eq!(parse(bad.clone()).unwrap_err().code, "bad_args", "{bad}");
        }
    }
}
