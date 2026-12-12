fn main() {
    // rust-embed embeds the files found at compile time but does not tell Cargo
    // to watch the folder, so newly added assets would not trigger a rebuild.
    println!("cargo:rerun-if-changed=../../assets");
}
