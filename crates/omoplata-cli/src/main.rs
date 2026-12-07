//! `omo`, the omoplata command line. All of the logic lives in the
//! `omoplata_cli` library so a forge can reuse the landing server
//! ([`omoplata_cli::sync`]); this binary only runs it.

fn main() {
    omoplata_cli::main()
}
