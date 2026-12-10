fn main() {
    // Rebuild when the embedded UI build changes.
    println!("cargo:rerun-if-changed=src/ui/next");
}
