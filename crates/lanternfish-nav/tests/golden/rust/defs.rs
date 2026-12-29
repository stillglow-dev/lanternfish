//! Golden: every Rust definition form (stock tags.scm and supplement).
/* block comment mentions parse_config */
use std::collections::{BTreeMap, HashMap as Map};
const MAX: usize = 8;
static GLOBAL: &str = "a string with parse_config inside";
pub struct Config {
    pub name: String,
    port: u16,
}
enum Mode {
    Fast,
    Slow(u8),
}
union Bits {
    i: u32,
}
type Alias = Config;
trait Store {
    type Item;
    fn get(&self) -> Self::Item;
    fn put(&mut self) {}
}
impl Config {
    fn new() -> Self {
        let raw = r#"raw string"#;
        let c = 'x';
        Config { name: raw.to_string(), port: MAX as u16 }
    }
}
fn parse_config() {}
mod inner {}
macro_rules! shout {
    () => {};
}
// line comment one
// line comment two
fn after_comments() {}
