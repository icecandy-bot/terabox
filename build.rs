fn main() {
    #[cfg(all(windows, feature = "mount"))]
    winfsp::build::winfsp_link_delayload();
}
