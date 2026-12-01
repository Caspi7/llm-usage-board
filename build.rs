fn main() {
    slint_build::compile("ui/app.slint").expect("Failed to compile ui/app.slint");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/LlmUsageBoard.ico");
        res.set("ProductName", "LLM Usage Board");
        res.set("FileDescription", "Live LLM Usage Desktop Board");
        res.set("LegalCopyright", "MIT License (Slint Royalty-Free)");
        if let Err(e) = res.compile() {
            println!("cargo:warning=winresource skipped: {e}");
        }
    }
}
