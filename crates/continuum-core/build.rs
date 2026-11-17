//! Links libopus for the `opus` feature. Static on macOS so the viewer's
//! staticlib carries it (the Swift app links only that); shared elsewhere.
fn main() {
  println!("cargo:rerun-if-changed=build.rs");
  if std::env::var_os("CARGO_FEATURE_OPUS").is_none() {
    return;
  }
  let lib = pkg_config::Config::new()
    .cargo_metadata(false)
    .probe("opus")
    .expect("libopus not found (pkg-config opus); install opus / libopus-dev");
  for dir in &lib.link_paths {
    println!("cargo:rustc-link-search=native={}", dir.display());
  }
  let kind = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
    "static"
  } else {
    "dylib"
  };
  println!("cargo:rustc-link-lib={kind}=opus");
}
