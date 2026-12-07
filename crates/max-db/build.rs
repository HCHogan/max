//! Rebuilds when SQL migrations change so `sqlx::migrate!` picks up updates.

fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
