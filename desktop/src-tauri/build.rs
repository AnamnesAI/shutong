fn main() {
  // kernel_matches embeds these files. Cargo otherwise does not reliably rebuild this crate
  // when include_bytes! points outside the package root.
  println!("cargo:rerun-if-changed=../src/bin/kernel.rs");
  println!("cargo:rerun-if-changed=../src/bin/governance/mod.rs");
  println!("cargo:rerun-if-changed=../src/bin/governance/backup.rs");
  println!("cargo:rerun-if-changed=../ui/dist/index.html");
  println!("cargo:rerun-if-changed=mobile-frontend/index.html");
  // include_image! caches decoded pixels; regenerate them when the template changes.
  println!("cargo:rerun-if-changed=icons/tray-template.png");
  tauri_build::build()
}
