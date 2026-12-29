#[path = "../../crates/module-sdk/win/resources.rs"]
mod resources;

fn main() {
    // Модуль переводит вывод программ из кодировки OEM, а UTF-8 подменила бы её собой.
    resources::embed(false);
}
