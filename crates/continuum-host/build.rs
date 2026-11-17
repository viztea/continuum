//! Generates NVENC bindings from the vendored `nvenc/nvEncodeAPI.h` (NVIDIA
//! Video Codec SDK header, MIT licensed) on Linux. The library itself is
//! loaded at runtime, so non-NVIDIA hosts build and run unchanged.

fn main() {
  println!("cargo:rerun-if-changed=nvenc/nvEncodeAPI.h");
  if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
    return;
  }
  #[cfg(target_os = "linux")]
  {
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("nvenc.rs");
    bindgen::Builder::default()
      .header("nvenc/nvEncodeAPI.h")
      .allowlist_type("NV_ENC.*|_NV_ENC.*|NVENCSTATUS|NV_ENCODE_API_FUNCTION_LIST|GUID")
      .allowlist_var("NVENC.*|NV_ENC.*")
      .derive_default(true)
      .layout_tests(false)
      .generate()
      .expect("generating NVENC bindings")
      .write_to_file(out)
      .expect("writing NVENC bindings");
  }
}
