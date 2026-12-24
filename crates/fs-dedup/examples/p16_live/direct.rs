use super::*;
use fs_semantics::disposition::Disposition;
use std::{sync::Barrier, time::Instant};
const BLOCKS: usize = 4096;
const OPS: usize = 16384;
fn next(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    *seed
}
fn data(seed: u64) -> [u8; 4096] {
    let mut out = [0; 4096];
    blake3::Hasher::new()
        .update(&seed.to_le_bytes())
        .finalize_xof()
        .fill(&mut out);
    out
}
// Precompute data and offsets, time only backend calls, check bytes afterwards.
pub fn run(fs: &Arc<DynOps>, mode: &str, every: usize) {
    let dir = VPath::new(b"/main/assets");
    fs.mkdir(&dir).unwrap();
    let mut streams = Vec::new();
    for i in 0..4 {
        let mut seed = 867 + i;
        let id = fs
            .create_or_open(
                &VPath::new(format!("/main/assets/f{i}").as_bytes()),
                Disposition::Create,
            )
            .unwrap()
            .file_id;
        let mut model = Vec::new();
        for j in 0..BLOCKS {
            let v = data(next(&mut seed));
            assert_eq!(fs.write(id, (j * 4096) as u64, &v).unwrap(), 4096);
            model.push(v);
        }
        let mut ops = Vec::new();
        for n in 0..OPS {
            let j = (next(&mut seed) >> 32) as usize % BLOCKS;
            let write = n % 2 == 0;
            if write {
                model[j] = data(next(&mut seed));
            }
            ops.push(((j * 4096) as u64, write, model[j]));
        }
        streams.push((id, ops, model));
    }
    fs.flush().unwrap();
    let barrier = Barrier::new(5);
    let (ms, mut flushes) = std::thread::scope(|s| {
        let mut workers = vec![];
        for (id, ops, _) in &streams {
            let start = &barrier;
            workers.push(s.spawn(move || {
                let mut buf = [0; 4096];
                let mut elapsed = Vec::new();
                start.wait();
                for (n, (off, write, v)) in ops.iter().enumerate() {
                    if *write {
                        assert_eq!(
                            meter::WRITE.measure(|| fs.write(*id, *off, v)).unwrap(),
                            4096
                        );
                    } else {
                        assert_eq!(
                            meter::READ
                                .measure(|| fs.read_file(*id, *off, &mut buf))
                                .unwrap(),
                            4096
                        );
                        assert_eq!(&buf, v);
                    }
                    if (n + 1) % every == 0 {
                        let t = Instant::now();
                        meter::FLUSH.measure(|| fs.flush_file(*id)).unwrap();
                        elapsed.push(t.elapsed().as_secs_f64() * 1000.);
                    }
                }
                elapsed
            }));
        }
        meter::enable(true);
        let start = Instant::now();
        barrier.wait();
        let times: Vec<_> = workers
            .into_iter()
            .flat_map(|w| w.join().unwrap())
            .collect();
        let ms = start.elapsed().as_secs_f64() * 1000.;
        meter::enable(false);
        (ms, times)
    });
    flushes.sort_by(f64::total_cmp);
    for (id, _, model) in &streams {
        let mut buf = [0; 4096];
        for (i, v) in model.iter().enumerate() {
            assert_eq!(
                fs.read_file(*id, (i * 4096) as u64, &mut buf).unwrap(),
                4096
            );
            assert_eq!(&buf, v);
        }
    }
    println!(
        "{}",
        serde_json::json!({"mode":mode,"every":every,"mixed_ms":ms,
        "fsync_p50":flushes[flushes.len()/2-1],"fsync_p99":flushes[(flushes.len()*99-1)/100],"profile":meter::report()})
    );
}
