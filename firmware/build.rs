fn main() {
    // Tests run on the computer, where there is no ESP-IDF to link.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("espidf") {
        embuild::espidf::sysenv::output();
    }
}
