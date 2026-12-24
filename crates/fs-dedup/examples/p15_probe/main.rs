//! P15 isolated metadata experiment. No production mount or store arguments.
mod baseline;
mod bench;
#[cfg(test)]
mod checks;
#[allow(dead_code)]
#[path = "../p3_probe/fixture.rs"]
mod fixture;
mod graph;
mod sample;
mod tree;

use std::{env, path::Path, time::Instant};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn main() -> Result {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let usage = "baseline NEW_DIR FILES_PER_SHAPE | bench SAMPLE_DIR wide|project btree|prolly 4|8|16 NEW_DB_OR_DASH | verify SAMPLE_DIR SHAPE METHOD KIB SNAPSHOT NEW_PAIR_DB";
    match args.as_slice() {
        [cmd, dir, n] if cmd == "baseline" => baseline::run(Path::new(dir), n.parse()?),
        [cmd, dir, shape, method, k, out] if cmd == "bench" => bench::run(
            Path::new(dir),
            shape,
            method,
            k.parse()?,
            Path::new(out),
            None,
        ),
        [cmd, dir, shape, method, k, out, pair] if cmd == "verify" => bench::run(
            Path::new(dir),
            shape,
            method,
            k.parse()?,
            Path::new(out),
            Some(Path::new(pair)),
        ),
        _ => Err(usage.into()),
    }
}
