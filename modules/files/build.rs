#[path = "../../crates/module-sdk/win/resources.rs"]
mod resources;

fn main() {
    resources::embed(true);
}
