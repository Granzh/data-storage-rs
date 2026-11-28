/// Tells Cargo to rerun this build script when the embedded migration files change.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
