fn main() {
  println!("cargo:rerun-if-changed=../ui/dist/index.html");
  println!("cargo:rerun-if-changed=mobile-frontend/index.html");
  // include_image! caches decoded pixels; regenerate them when the template changes.
  println!("cargo:rerun-if-changed=icons/tray-template.png");
  tauri_build::build()
}
