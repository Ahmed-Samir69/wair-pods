//! Log lines on stderr, with the time since start, for `log`'s macros in every crate.

use std::sync::OnceLock;
use std::time::Instant;

struct Logger(Instant);

impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool { m.level() <= log::Level::Info }

    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("{:>8.3} {:<5} {}", self.0.elapsed().as_secs_f64(), r.level(), r.args());
        }
    }

    fn flush(&self) {}
}

pub fn init() {
    static LOGGER: OnceLock<Logger> = OnceLock::new();
    if log::set_logger(LOGGER.get_or_init(|| Logger(Instant::now()))).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}
