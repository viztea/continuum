use std::path::PathBuf;
use std::process::Command;

fn main() {
  slint_build::compile("ui/app.slint").expect("compiling the Slint UI");

  // Shaders → SPIR-V with glslc (shaderc).
  let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
  for name in ["video.vert", "video.frag", "overlay.frag"] {
    let src = PathBuf::from("shaders").join(name);
    println!("cargo:rerun-if-changed={}", src.display());
    let status = Command::new("glslc")
      .args(["-O", "--target-env=vulkan1.1", "-o"])
      .arg(out.join(format!("{name}.spv")))
      .arg(&src)
      .status()
      .expect("running glslc (install shaderc)");
    assert!(status.success(), "glslc failed on {name}");
  }
}
