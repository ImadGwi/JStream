//! Embeds the Windows icon and version information into `jstream.exe`.
//!
//! The window icon at runtime is set from the PNG in `main.rs`; the `.ico`
//! compiled here is what Windows Explorer, the taskbar, and Task Manager read
//! from the executable file itself.

fn main() {
    println!("cargo:rerun-if-changed=../assets/jstream-icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    #[cfg(windows)]
    {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("../assets/jstream-icon.ico");
        resource.set("FileDescription", "JStream - large JSON viewer");
        resource.set("ProductName", "JStream");
        resource.set("CompanyName", "imadGwi");
        resource.set("LegalCopyright", "Copyright (c) imadGwi");
        resource.set("OriginalFilename", "jstream.exe");

        if let Ok(version) = std::env::var("CARGO_PKG_VERSION") {
            resource.set("FileVersion", &version);
            resource.set("ProductVersion", &version);
        }

        resource
            .compile()
            .expect("failed to compile the Windows icon resource");
    }
}
