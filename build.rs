fn main() {
    slint_build::compile("ui/app.slint").expect("Failed to compile ui/app.slint");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/LlmUsageBoard.ico");
        res.set("ProductName", "LLM Usage Board");
        res.set("FileDescription", "Live LLM Usage Desktop Board");
        res.set("LegalCopyright", "Copyright (c) 2026 Caspi7 — Elastic License 2.0 (ELv2)");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winresource skipped: {e}");
        }
    }
}
