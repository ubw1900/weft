wit_bindgen::generate!({
    path: "wit",
    pub_export_macro: true,
});

#[cfg(target_arch = "wasm32")]
#[used]
#[unsafe(link_section = "zed:api-version")]
pub static EDITOR_API_VERSION: [u8; 6] = [0, 1, 0, 0, 0, 0];
