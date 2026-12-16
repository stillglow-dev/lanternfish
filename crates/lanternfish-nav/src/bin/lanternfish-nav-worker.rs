//! Test helper (docs/design/nav.md §5): the nav worker as its own binary,
//! so `lanternfish-nav`'s tests can spawn it through
//! `CARGO_BIN_EXE_lanternfish-nav-worker`. Not packaged; the shipped
//! binaries run `lanternfish_nav::worker::main` under `__nav-worker`.

fn main() {
    lanternfish_nav::worker::main()
}
