// The SQL files in migrations/ are built into the binary: rebuild when they change.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
