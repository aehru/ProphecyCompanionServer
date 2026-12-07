// `sqlx::migrate!` embeds migrations/ at compile time; without this, adding a
// new .sql file would not trigger a rebuild.
fn main() {
    println!("cargo:rerun-if-changed=migrations");
}
