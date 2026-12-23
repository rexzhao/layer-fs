//! `dedupfs` CLI — Unity-focused multi-workspace deduplicating WinFsp filesystem.
//!
//! Store discovery order (except init and migrate):
//!   1. Explicit `--store <dir>` / `--store=<dir>` flag (anywhere on the command line)
//!   2. Current directory or nearest ancestor containing `store.json` + metadata database
//!   3. `DEDUPFS_STORE` environment variable

use fs_dedup::{
    request_umount, run_mount, spawn_daemon_mount, Codec, DedupStore, ImportProgress, MountOptions, StoreConfig,
    DEFAULT_CACHE_BYTES, DEFAULT_PACK_TARGET_BYTES, DEFAULT_WORKSPACE,
    UNITY_IMPORT_EXCLUDE_PRESET, UNITY_NO_DEDUP_PRESET,
};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn is_store_dir(path: &Path) -> bool {
    path.join("store.json").is_file()
        && (path.join(fs_dedup::meta::META_FILE).is_file() || path.join("meta.sqlite").is_file())
}

fn discover_store(explicit: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    if let Ok(mut cur) = std::env::current_dir() {
        loop {
            if is_store_dir(&cur) {
                return Ok(cur);
            }
            if !cur.pop() {
                break;
            }
        }
    }
    if let Some(env) = std::env::var_os("DEDUPFS_STORE") {
        if !env.is_empty() {
            return Ok(PathBuf::from(env));
        }
    }
    Err("no dedup store found; run from inside a store directory, pass `--store <dir>`, or set DEDUPFS_STORE".to_owned())
}

fn parse_size(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_uppercase();
    let (num_str, mult): (&str, u64) =
        if let Some(v) = s.strip_suffix("GIB").or_else(|| s.strip_suffix('G')) {
            (v, 1024 * 1024 * 1024)
        } else if let Some(v) = s.strip_suffix("MIB").or_else(|| s.strip_suffix('M')) {
            (v, 1024 * 1024)
        } else if let Some(v) = s.strip_suffix("KIB").or_else(|| s.strip_suffix('K')) {
            (v, 1024)
        } else {
            (s.as_str(), 1)
        };
    let n: u64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid size {raw:?}"))?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("size overflow {raw:?}"))
}

fn fmt_bytes(b: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let f = b as f64;
    if f >= GIB {
        format!("{:.2} GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.1} MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.1} KiB", f / KIB)
    } else {
        format!("{b} B")
    }
}

fn print_help() {
    println!(
        "dedupfs — streamlined multi-workspace deduplicating WinFsp filesystem\n\n\
         STORE DISCOVERY (except init and migrate):\n  \
           1. `--store <dir>` (anywhere on the command line)\n  \
           2. Current directory or nearest ancestor store\n  \
           3. `DEDUPFS_STORE` environment variable\n\n\
         COMMANDS:\n  \
           dedupfs init [dir] [--codec zstd1|lz4|none] [--pack-size 128M] [--exclude <pat>] [--no-dedup <pat>] [--unity-preset]\n  \
           dedupfs migrate <store> [--dry-run | --to <new-dir> | --status | --rollback]\n  \
           dedupfs config [--add-exclude <pat>] [--rm-exclude <pat>] [--add-no-dedup <pat>] [--rm-no-dedup <pat>] [--unity-preset]\n  \
           dedupfs import <source_dir> [target_path] [--name <ws>] [--to <target_path>] [--update] [--exclude <pat>] [--threads N] [--stream-pinned]  (default ws: `main`)\n  \
           dedupfs cp <src> <dst> [--ws <name>] [--into] [-k] [--allow-self]  (store-internal zero-copy; destination must not exist; default ws: `main`)\n  \
           dedupfs link [--ws name] [--upgrade] <src> <dst> | links <path|--all|--downgrade> | unlink <path>\n  \
           dedupfs create <ws>\n  \
           dedupfs clone [src_ws] <new_ws>  (default src_ws: `main`)\n  \
           dedupfs rm <ws>\n  \
           dedupfs list\n  \
           dedupfs stats [--rebuild]\n  \
           dedupfs cache [--pid N] clear | trim-handles | resize <size>\n  \
           dedupfs dedup [ws] [--idle 0]\n  \
           dedupfs gc [--threshold 30]\n  \
           dedupfs scrub [--status | [--restart] [--batches N]]  (default: resume one batch)\n  \
           dedupfs fsck [--fix] [--verify-packs] [--verify-stats]\n  \
           dedupfs mounts  (active mounts and resident metadata statistics)\n  \
           dedupfs mount [ws] <mount_point> [-d|--daemon] [--auto-gc | --no-auto-gc] [--net | --mount-manager] [--unc \\server\\share] [--cache 256M] [--dedup-interval 60] [--dedup-idle 30] [--info-timeout 5000|infinite] [--meta-mode sqlite|resident] [--fast-read]  (default ws: `main`)\n  \
           dedupfs umount <mount_point> [--force]"
    );
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    // Extract global `--store <dir>` / `--store=<dir>` anywhere on the command line.
    let mut explicit_store: Option<PathBuf> = None;
    let mut args: Vec<String> = Vec::with_capacity(raw_args.len());
    let mut k = 0;
    while k < raw_args.len() {
        if raw_args[k] == "--store" {
            let val = raw_args
                .get(k + 1)
                .ok_or("--store requires a directory path")?;
            explicit_store = Some(PathBuf::from(val));
            k += 2;
        } else if let Some(val) = raw_args[k].strip_prefix("--store=") {
            explicit_store = Some(PathBuf::from(val));
            k += 1;
        } else {
            args.push(raw_args[k].clone());
            k += 1;
        }
    }

    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return Ok(());
    }

    match args[0].as_str() {
        "-V" | "--version" => {
            let version = option_env!("DEDUPFS_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
            println!("dedupfs {version}");
        }
        "migrate" => {
            use fs_dedup::migrate::{self, Mode};
            let usage = "usage: dedupfs migrate <store> [--dry-run | --to <new-dir> | --status | --rollback]";
            if explicit_store.is_some() || args.len() < 2 {
                return Err(usage.into());
            }
            let root = Path::new(&args[1]);
            match &args[2..] {
                [] => println!(
                    "{}\nv2 ready, rollback allowed until writable open",
                    migrate::upgrade(root, Mode::InPlace)?
                ),
                [flag] if flag == "--dry-run" => {
                    println!("dry run: {}", migrate::upgrade(root, Mode::DryRun)?)
                }
                [flag] if flag == "--status" => println!("{}", migrate::status(root)?),
                [flag] if flag == "--rollback" => {
                    migrate::rollback(root)?;
                    println!("restored v1");
                }
                [flag, dst] if flag == "--to" => println!(
                    "{}\nv2 copy ready at {dst}",
                    migrate::upgrade(root, Mode::Copy(Path::new(dst)))?
                ),
                _ => return Err(usage.into()),
            }
        }
        "init" => {
            let mut cfg = StoreConfig::default();
            let mut pos: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--codec" => {
                        let raw = args.get(i + 1).ok_or("--codec requires a value")?;
                        cfg.codec = Codec::parse(raw)?;
                        i += 2;
                    }
                    "--pack-size" => {
                        let raw = args.get(i + 1).ok_or("--pack-size requires a value")?;
                        cfg.pack_target_bytes = parse_size(raw)?;
                        i += 2;
                    }
                    "--exclude" => {
                        let raw = args.get(i + 1).ok_or("--exclude requires a pattern")?;
                        push_unique(&mut cfg.import_exclude, raw);
                        i += 2;
                    }
                    "--no-dedup" => {
                        let raw = args.get(i + 1).ok_or("--no-dedup requires a pattern")?;
                        push_unique(&mut cfg.no_dedup, raw);
                        i += 2;
                    }
                    "--unity-preset" => {
                        for &p in UNITY_IMPORT_EXCLUDE_PRESET {
                            push_unique(&mut cfg.import_exclude, p);
                        }
                        for &p in UNITY_NO_DEDUP_PRESET {
                            push_unique(&mut cfg.no_dedup, p);
                        }
                        i += 1;
                    }
                    "--verify-reads" => {
                        let raw = args
                            .get(i + 1)
                            .ok_or("--verify-reads requires true|false")?;
                        cfg.verify_reads = raw.parse()?;
                        i += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown option {other:?}").into());
                    }
                    other => {
                        pos.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            if pos.len() > 1 {
                return Err(
                    "usage: dedupfs init [dir] [--codec zstd1|lz4|none] [--pack-size 128M] [--exclude <pat>] [--no-dedup <pat>] [--unity-preset]"
                        .into(),
                );
            }
            let store_dir = pos
                .first()
                .map(PathBuf::from)
                .or(explicit_store)
                .unwrap_or_else(|| PathBuf::from("."));
            let store = DedupStore::init(&store_dir, cfg)?;
            store.create_workspace(DEFAULT_WORKSPACE)?;
            println!(
                "initialized dedup store at {} (default_ws={}, codec={}, pack_size={}, import_exclude={}, no_dedup={})",
                store.root().display(),
                DEFAULT_WORKSPACE,
                store.config().codec.as_str(),
                fmt_bytes(store.config().pack_target_bytes),
                store.config().import_exclude.len(),
                store.config().no_dedup.len(),
            );
        }
        "config" => {
            let mut add_exclude: Vec<String> = Vec::new();
            let mut rm_exclude: Vec<String> = Vec::new();
            let mut add_no_dedup: Vec<String> = Vec::new();
            let mut rm_no_dedup: Vec<String> = Vec::new();
            let mut unity_preset = false;
            let mut set_verify_reads: Option<bool> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--show" => {
                        i += 1;
                    }
                    "--add-exclude" => {
                        add_exclude.push(
                            args.get(i + 1)
                                .ok_or("--add-exclude requires a pattern")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--rm-exclude" => {
                        rm_exclude.push(
                            args.get(i + 1)
                                .ok_or("--rm-exclude requires a pattern")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--add-no-dedup" => {
                        add_no_dedup.push(
                            args.get(i + 1)
                                .ok_or("--add-no-dedup requires a pattern")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--rm-no-dedup" => {
                        rm_no_dedup.push(
                            args.get(i + 1)
                                .ok_or("--rm-no-dedup requires a pattern")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--unity-preset" => {
                        unity_preset = true;
                        i += 1;
                    }
                    "--verify-reads" => {
                        let raw = args
                            .get(i + 1)
                            .ok_or("--verify-reads requires true|false")?;
                        set_verify_reads = Some(raw.parse()?);
                        i += 2;
                    }
                    other => {
                        return Err(format!(
                            "unknown option {other:?}; usage: dedupfs [--store <dir>] config [--add-exclude <pat>] [--rm-exclude <pat>] [--add-no-dedup <pat>] [--rm-no-dedup <pat>] [--unity-preset] [--verify-reads true|false]"
                        )
                        .into());
                    }
                }
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let modified = !add_exclude.is_empty()
                || !rm_exclude.is_empty()
                || !add_no_dedup.is_empty()
                || !rm_no_dedup.is_empty()
                || unity_preset
                || set_verify_reads.is_some();
            let cfg = if modified {
                DedupStore::update_config(&store_dir, |cfg| {
                    if unity_preset {
                        for &p in UNITY_IMPORT_EXCLUDE_PRESET {
                            push_unique(&mut cfg.import_exclude, p);
                        }
                        for &p in UNITY_NO_DEDUP_PRESET {
                            push_unique(&mut cfg.no_dedup, p);
                        }
                    }
                    for p in &add_exclude {
                        push_unique(&mut cfg.import_exclude, p);
                    }
                    for p in &rm_exclude {
                        cfg.import_exclude.retain(|x| !x.eq_ignore_ascii_case(p));
                    }
                    for p in &add_no_dedup {
                        push_unique(&mut cfg.no_dedup, p);
                    }
                    for p in &rm_no_dedup {
                        cfg.no_dedup.retain(|x| !x.eq_ignore_ascii_case(p));
                    }
                    if let Some(v) = set_verify_reads {
                        cfg.verify_reads = v;
                    }
                })?
            } else {
                DedupStore::read_config(&store_dir)?
            };
            println!("store          : {}", store_dir.display());
            println!("codec          : {}", cfg.codec.as_str());
            println!("pack_target    : {}", fmt_bytes(cfg.pack_target_bytes));
            println!("verify_reads   : {}", cfg.verify_reads);
            println!("import_exclude : {:?}", cfg.import_exclude);
            println!("no_dedup       : {:?}", cfg.no_dedup);
        }
        "create" => {
            if args.len() != 2 {
                return Err("usage: dedupfs [--store <dir>] create <ws>".into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let ws_name = args[1].as_str();
            let store = DedupStore::open(&store_dir)?;
            let ws_id = store.create_workspace(ws_name)?;
            println!("created workspace `{ws_name}` (id={ws_id})");
        }
        "import" => {
            let mut ws_name: Option<String> = None;
            let mut target_path: Option<String> = None;
            let mut update = false;
            let mut extra_excludes: Vec<String> = Vec::new();
            let mut stream_pinned = false;
            let mut threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(8);
            let mut pos: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--name" => {
                        ws_name = Some(args.get(i + 1).ok_or("--name requires a value")?.clone());
                        i += 2;
                    }
                    "--to" => {
                        target_path =
                            Some(args.get(i + 1).ok_or("--to requires a target path")?.clone());
                        i += 2;
                    }
                    "--update" | "-u" => {
                        update = true;
                        i += 1;
                    }
                    "--exclude" => {
                        extra_excludes.push(
                            args.get(i + 1)
                                .ok_or("--exclude requires a pattern")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "--stream-pinned" => {
                        stream_pinned = true;
                        i += 1;
                    }
                    "--threads" | "-j" => {
                        let raw = args.get(i + 1).ok_or("--threads requires a value")?;
                        threads = raw.parse::<usize>()?.max(1);
                        i += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown option {other:?}").into());
                    }
                    other => {
                        pos.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            if pos.is_empty() || pos.len() > 2 || (pos.len() == 2 && target_path.is_some()) {
                return Err(
                    "usage: dedupfs [--store <dir>] import <source_dir> [target_path] [--name <ws>] [--to <target_path>] [--update] [--exclude <pat>] [--threads N] [--stream-pinned]"
                        .into(),
                );
            }
            if pos.len() == 2 {
                target_path = Some(pos[1].clone());
            }
            // Support `@<ws>:<subpath>` shorthand in `target_path`.
            if let Some(raw_target) = target_path.clone() {
                if let Some(rest) = raw_target.strip_prefix('@') {
                    let Some((w, sub)) = rest.split_once(':') else {
                        return Err(format!(
                            "target path {raw_target:?}: `@` must be followed by `<workspace>:<path>`"
                        )
                        .into());
                    };
                    if w.is_empty() {
                        return Err(
                            format!("target path {raw_target:?}: workspace name is empty").into(),
                        );
                    }
                    if let Some(ref explicit_ws) = ws_name {
                        if explicit_ws != w {
                            return Err(format!(
                                "conflicting workspace names: --name {explicit_ws:?} vs @{w}:..."
                            )
                            .into());
                        }
                    } else {
                        ws_name = Some(w.to_owned());
                    }
                    target_path = if sub.is_empty() {
                        None
                    } else {
                        Some(sub.to_owned())
                    };
                }
            }

            let store_dir = discover_store(explicit_store.as_deref())?;
            let src_path = PathBuf::from(&pos[0]);
            let store = DedupStore::open(&store_dir)?;
            let ws = match ws_name {
                Some(w) => w,
                None if target_path.is_some() || update => store
                    .resolve_default_workspace()
                    .unwrap_or_else(|_| DEFAULT_WORKSPACE.to_owned()),
                None => DEFAULT_WORKSPACE.to_owned(),
            };
            let start = Instant::now();
            let cb = Box::new(move |p: ImportProgress| {
                let secs = start.elapsed().as_secs_f64().max(0.001);
                let mb_s = p.logical_bytes as f64 / (1024.0 * 1024.0) / secs;
                let m = p.pipeline;
                eprintln!("  {} scan={} active={} copying={} chunks={} copied={} packed={} committed={} synced={} idle={}s",
                    m.stage, m.scanned, m.active, m.copying, fmt_bytes(m.chunk_bytes),
                    fmt_bytes(m.copied_bytes), fmt_bytes(m.packed_bytes), m.committed, m.synced, m.idle_secs);
                if m.oldest_secs >= 5 {
                    eprintln!("  slow file inode={} elapsed={}s", m.oldest_inode, m.oldest_secs);
                }
                if m.idle_secs >= 15 {
                    let level = match m.idle_secs { 180.. => "stalled", 60.. => "warning", _ => "waiting" };
                    eprintln!("  [{level}] no observed progress for {}s (pending I/O may still complete)", m.idle_secs);
                }
                if update {
                    eprintln!(
                        "  [{:>5.0}s] {:>9} files (unchanged={}, updated={}, removed={}, excluded={}), {} logical -> {} new unique ({} stored), {:.0} MB/s",
                        secs,
                        p.files,
                        p.unchanged_files,
                        p.updated_files,
                        p.removed_entries,
                        p.excluded_entries,
                        fmt_bytes(p.logical_bytes),
                        fmt_bytes(p.new_unique_bytes),
                        fmt_bytes(p.stored_bytes),
                        mb_s,
                    );
                } else {
                    eprintln!(
                        "  [{:>5.0}s] {:>9} files (excluded={}), {} logical -> {} new unique ({} stored), {:.0} MB/s",
                        secs,
                        p.files,
                        p.excluded_entries,
                        fmt_bytes(p.logical_bytes),
                        fmt_bytes(p.new_unique_bytes),
                        fmt_bytes(p.stored_bytes),
                        mb_s,
                    );
                }
            });
            let control = fs_dedup::ImportControl::default().stream_pinned(stream_pinned);
            #[cfg(windows)]
            handle_import_interrupt(control.clone());
            let sum = store.import_controlled(
                &src_path,
                &ws,
                target_path.as_deref(),
                threads,
                &extra_excludes,
                update,
                control,
                Some(cb),
            )?;
            let target_label = match target_path.as_deref() {
                Some(sub) => format!("`{}:{sub}`", sum.workspace),
                None => format!("`{}`", sum.workspace),
            };
            if update {
                println!(
                    "updated {target_label} (ws_id={}): {} files (unchanged={}, updated={}, added={}, removed={}, excluded={}), {} dirs, {} logical -> {} new unique ({} stored, {} hot-DB pinned, {} errors) in {:.1}s",
                    sum.ws_id,
                    sum.files,
                    sum.unchanged_files,
                    sum.updated_files,
                    sum.files.saturating_sub(sum.unchanged_files + sum.updated_files),
                    sum.removed_entries,
                    sum.excluded_entries,
                    sum.dirs,
                    fmt_bytes(sum.logical_bytes),
                    fmt_bytes(sum.new_unique_bytes),
                    fmt_bytes(sum.stored_bytes),
                    sum.overlay_pinned_files,
                    sum.errors,
                    sum.elapsed_secs,
                );
            } else {
                println!(
                    "imported {target_label} (ws_id={}): {} files (excluded={}), {} dirs, {} logical -> {} new unique ({} stored, {} hot-DB pinned, {} errors) in {:.1}s ({:.0} MB/s)",
                    sum.ws_id,
                    sum.files,
                    sum.excluded_entries,
                    sum.dirs,
                    fmt_bytes(sum.logical_bytes),
                    fmt_bytes(sum.new_unique_bytes),
                    fmt_bytes(sum.stored_bytes),
                    sum.overlay_pinned_files,
                    sum.errors,
                    sum.elapsed_secs,
                    sum.logical_bytes as f64 / (1024.0 * 1024.0) / sum.elapsed_secs.max(0.001),
                );
            }
        }
        "links" if args.len() == 2 && args[1] == "--downgrade" => {
            fs_dedup::links::downgrade(&discover_store(explicit_store.as_deref())?)?;
        }
        "link" | "links" | "unlink" => {
            let mut ws = None;
            let mut pos = Vec::new();
            let mut upgrade = false;
            let mut all = false;
            let mut it = args[1..].iter();
            while let Some(arg) = it.next() {
                match arg.as_str() {
                    "--ws" => ws = Some(it.next().ok_or("missing workspace")?.as_str()),
                    "--upgrade" if args[0] == "link" => upgrade = true,
                    "--all" if args[0] == "links" => all = true,
                    "--" => {
                        pos.extend(it.map(String::as_str));
                        break;
                    }
                    s if s.starts_with('-') => {
                        return Err(format!("invalid link option {s}").into())
                    }
                    s => pos.push(s),
                }
            }
            let root = discover_store(explicit_store.as_deref())?;
            let ws = ws.unwrap_or(DEFAULT_WORKSPACE);
            match (args[0].as_str(),pos.as_slice(),all) {
                ("link",[src,dst],false) => fs_dedup::links::edit(&root,ws,src,Some(dst),upgrade)?,
                ("unlink",[src],false) => fs_dedup::links::edit(&root,ws,src,None,false)?,
                ("links",[_],false) | ("links",[],true) => {
                    for (id,name) in fs_dedup::links::list(&root,ws,pos.first().copied())? {
                        println!("{id}\t{name}");
                    }
                }
                _ => return Err("usage: link [--upgrade] src dst | links <path|--all> | unlink path [--ws name]".into()),
            }
        }
        "clone" => {
            if args.len() != 2 && args.len() != 3 {
                return Err("usage: dedupfs [--store <dir>] clone [src_ws] <new_ws>".into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let store = DedupStore::open(&store_dir)?;
            let (src_ws, new_ws) = if args.len() == 2 {
                (store.resolve_default_workspace()?, args[1].clone())
            } else {
                (args[1].clone(), args[2].clone())
            };
            let t0 = Instant::now();
            let ws_id = store.clone_workspace(&src_ws, &new_ws)?;
            println!(
                "cloned `{src_ws}` -> `{new_ws}` (ws_id={ws_id}) in {:.2}s (0 bytes copied)",
                t0.elapsed().as_secs_f64()
            );
        }
        "rm" => {
            if args.len() != 2 {
                return Err("usage: dedupfs [--store <dir>] rm <ws>".into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let ws = args[1].as_str();
            let store = DedupStore::open(&store_dir)?;
            store.remove_workspace(ws)?;
            println!("removed workspace `{ws}` (run `dedupfs gc` to reclaim dead pack space)");
        }
        "cp" => {
            let mut ws: Option<String> = None;
            let mut opts = fs_dedup::CopyOptions::default();
            let mut pos: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--ws" => {
                        ws = Some(
                            args.get(i + 1)
                                .ok_or("--ws requires a workspace name")?
                                .clone(),
                        );
                        i += 2;
                    }
                    "-n" | "--no-clobber" => {
                        return Err(
                            "`-n` is redundant: `cp` never replaces an existing destination".into(),
                        );
                    }
                    "--into" => {
                        opts.into = true;
                        i += 1;
                    }
                    "-k" | "--keep-going" => {
                        opts.keep_going = true;
                        i += 1;
                    }
                    "--allow-self" => {
                        opts.allow_self = true;
                        i += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "unknown option {other:?}; usage: dedupfs [--store <dir>] cp [--ws <name>] \
                             [--into] [-k|--keep-going] [--allow-self] <src> <dst>"
                        )
                        .into());
                    }
                    other => {
                        pos.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            if pos.len() != 2 {
                return Err("usage: dedupfs [--store <dir>] cp [--ws <name>] [--into] \
                     [-k|--keep-going] [--allow-self] <src> <dst>"
                    .into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;

            // A workspace named in either path (`@ws:...`) must be the mounted one for the
            // in-process route; otherwise a bare path falls back to `--ws`.
            let named: Vec<&str> = pos
                .iter()
                .filter_map(|p| p.strip_prefix('@'))
                .filter_map(|rest| rest.split_once(':').map(|(ws, _)| ws))
                .collect();
            let mut active_pipe = fs_dedup::mount::active_mount_info_for_store(&store_dir);
            if active_pipe.is_none() {
                if let Some(mp) = fs_dedup::mount::has_active_mount_lock(&store_dir) {
                    let deadline = Instant::now() + std::time::Duration::from_secs(5);
                    while Instant::now() < deadline {
                        if let Some(info) =
                            fs_dedup::mount::active_mount_info_for_store(&store_dir)
                        {
                            active_pipe = Some(info);
                            break;
                        }
                        if fs_dedup::mount::has_active_mount_lock(&store_dir).is_none() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    if active_pipe.is_none()
                        && fs_dedup::mount::has_active_mount_lock(&store_dir).is_some()
                    {
                        return Err(format!(
                            "mount at {mp} is active but its control pipe did not respond; retry `cp` shortly"
                        )
                        .into());
                    }
                }
            }
            if let Some((mount_point, mounted_ws, pipe)) = active_pipe {
                if named.iter().all(|w| *w == mounted_ws.as_str()) {
                    let t0 = Instant::now();
                    let (summary, details) = fs_dedup::mount::live_cp(
                        &pipe,
                        pos[0].as_str(),
                        pos[1].as_str(),
                        opts,
                    )?;
                    println!(
                        "copied {} -> {} through mount {mount_point} in {:.2}s ({summary})",
                        pos[0],
                        pos[1],
                        t0.elapsed().as_secs_f64()
                    );
                    for detail in details {
                        println!("  ! {detail}");
                    }
                    return Ok(());
                }
            }

            let store = DedupStore::open(&store_dir)?;
            let resolved_ws = match ws {
                Some(w) => w,
                None => match named.first() {
                    Some(w) => (*w).to_owned(),
                    None => store.resolve_default_workspace()?,
                },
            };
            let backend = fs_dedup::DedupWorkspaceBackend::open(store, &resolved_ws)?;
            let t0 = Instant::now();
            let summary = backend.copy_tree(pos[0].as_str(), pos[1].as_str(), opts)?;
            println!(
                "copied {} -> {} in {:.2}s: {} file(s), {} dir(s), {} ({} chunk refs shared, {} overlay bytes)",
                pos[0],
                pos[1],
                t0.elapsed().as_secs_f64(),
                summary.files,
                summary.dirs,
                fmt_bytes(summary.bytes),
                summary.shared_chunks,
                fmt_bytes(summary.overlay_bytes),
            );
            for detail in &summary.errors {
                println!("  ! {detail}");
            }
        }
        "list" => {
            if args.len() != 1 {
                return Err("usage: dedupfs [--store <dir>] list".into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let list = DedupStore::list_workspaces_readonly(&store_dir)?;
            println!(
                "{:<4} {:<24} {:>10} {:>8} {:>12} {:>12}",
                "ID", "Workspace", "Files", "Dirs", "Logical", "Overlay"
            );
            for w in list {
                println!(
                    "{:<4} {:<24} {:>10} {:>8} {:>12} {:>12}",
                    w.ws_id,
                    w.name,
                    w.files,
                    w.dirs,
                    fmt_bytes(w.logical_bytes),
                    fmt_bytes(w.overlay_bytes),
                );
            }
        }
        "stats" => {
            let rebuild = args.len() == 2 && args[1] == "--rebuild";
            if args.len() != 1 && !rebuild {
                return Err("usage: dedupfs [--store <dir>] stats [--rebuild]".into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            if rebuild {
                DedupStore::open(&store_dir)?.rebuild_stats()?;
            }
            let config = DedupStore::read_config(&store_dir)?;
            let s = DedupStore::read_stats_readonly(&store_dir)?;
            let physical = s.pack_disk_bytes + s.overlay_bytes + s.meta_db_bytes;
            let saved_pct = if s.total_logical_bytes == 0 {
                0.0
            } else {
                (1.0 - (physical as f64 / s.total_logical_bytes as f64)) * 100.0
            };
            println!("store          : {}", store_dir.display());
            println!(
                "config         : codec={}, pack_target={}",
                config.codec.as_str(),
                fmt_bytes(config.pack_target_bytes)
            );
            println!("workspaces     : {}", s.workspaces);
            println!(
                "logical data   : {} ({} files)",
                fmt_bytes(s.total_logical_bytes),
                s.total_files
            );
            println!(
                "unique chunks  : {} chunks, {} raw -> {} stored",
                s.unique_chunks,
                fmt_bytes(s.unique_raw_bytes),
                fmt_bytes(s.stored_chunk_bytes),
            );
            println!(
                "packs on disk  : {} packs, {} total ({} dead)",
                s.pack_count,
                fmt_bytes(s.pack_disk_bytes),
                fmt_bytes(s.pack_dead_bytes)
            );
            println!(
                "online GC      : {} empty packs ({} eligible)",
                s.empty_packs, fmt_bytes(s.empty_pack_bytes)
            );
            let frag = &s.fragmentation;
            for (range, group) in ["<30%", "30..<50%", "50..<75%", "75..<90%", ">=90%"]
                .iter().zip(&frag.buckets)
            {
                println!("sealed mixed   : {range:>8} dead: {} packs, {} live, {} dead",
                    group.packs, fmt_bytes(group.live_bytes), fmt_bytes(group.dead_bytes));
            }
            println!("offline estimate (>=90% dead, <=16 MiB live): {} packs, rewrite {}, reclaim ~{}",
                frag.candidates.packs, fmt_bytes(frag.candidates.live_bytes), fmt_bytes(frag.candidates.dead_bytes));
            println!("best one pack  : rewrite {}, reclaim ~{}",
                fmt_bytes(frag.best.live_bytes), fmt_bytes(frag.best.dead_bytes));
            println!(
                "overlay files  : {} files ({})",
                s.overlay_files,
                fmt_bytes(s.overlay_bytes)
            );
            println!("meta.v2.sqlite : {}", fmt_bytes(s.meta_db_bytes));
            println!(
                "total physical : {} (net savings: {:.1}%)",
                fmt_bytes(physical),
                saved_pct
            );
        }
        "cache" => {
            use fs_dedup::mount::{manage_cache, CacheAction};
            let (pid, command) = match &args[1..] {
                [flag, id, rest @ ..] if flag == "--pid" => {
                    (Some(id.parse::<u32>().map_err(|_| "invalid mount PID")?), rest)
                }
                rest => (None, rest),
            };
            let action = match command {
                [cmd] if cmd == "clear" => CacheAction::Clear,
                [cmd] if cmd == "trim-handles" => CacheAction::TrimHandles,
                [cmd, size] if cmd == "resize" => CacheAction::Resize(
                    usize::try_from(parse_size(size)?).map_err(|_| "cache size too large")?,
                ),
                _ => return Err("usage: dedupfs [--store <dir>] cache [--pid N] clear | trim-handles | resize <size>".into()),
            };
            let store = discover_store(explicit_store.as_deref())?;
            let stats = manage_cache(&store, pid, action).map_err(|e| e.to_string())?;
            println!("{}", serde_json::to_string(&stats).unwrap());
        }
        "dedup" => {
            let mut idle_secs = 0u64;
            let mut pos: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--idle" => {
                        idle_secs = args.get(i + 1).ok_or("--idle requires seconds")?.parse()?;
                        i += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown option {other:?}").into());
                    }
                    other => {
                        pos.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            if pos.len() > 1 {
                return Err("usage: dedupfs [--store <dir>] dedup [ws] [--idle 0]".into());
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let ws = pos.first().map(String::as_str);
            if let Some(reply) = fs_dedup::mount::forward_dedup_if_mounted(&store_dir, ws, idle_secs)? {
                println!("{reply}");
                return Ok(());
            }
            let store = DedupStore::open(&store_dir)?;
            let sum = store.dedup_workspace(ws, idle_secs, |_, _| false)?;
            println!(
                "deduped {} / {} overlay files: {} raw -> {} new stored, reclaimed {} from overlay",
                sum.deduped_files,
                sum.scanned,
                fmt_bytes(sum.raw_bytes),
                fmt_bytes(sum.stored_bytes),
                fmt_bytes(sum.reclaimed_overlay_bytes),
            );
        }
        "gc" => {
            let mut threshold = 30u8;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--threshold" => {
                        threshold = args
                            .get(i + 1)
                            .ok_or("--threshold requires percentage 0..100")?
                            .parse()?;
                        i += 2;
                    }
                    other => {
                        return Err(format!(
                            "unexpected argument {other:?}; usage: dedupfs [--store <dir>] gc [--threshold 30]"
                        )
                        .into());
                    }
                }
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            let store = DedupStore::open(&store_dir)?;
            let sum = store.gc(threshold)?;
            println!(
                "gc complete: deleted {} empty pack(s), compacted {} pack(s) ({} chunks moved), reclaimed {}",
                sum.deleted_empty_packs,
                sum.compacted_packs,
                sum.moved_chunks,
                fmt_bytes(sum.reclaimed_disk_bytes),
            );
            if sum.skipped_corrupt_packs > 0 {
                eprintln!(
                    "warning: skipped {} corrupt pack(s); run `dedupfs fsck --verify-packs` to inspect",
                    sum.skipped_corrupt_packs
                );
            }
        }
        "scrub" => {
            use fs_dedup::scrub::Scrub;
            let store = discover_store(explicit_store.as_deref())?;
            let progress = if args[1..] == ["--status"] {
                let Some(saved) = Scrub::status(&store)? else {
                    println!("scrub: not started");
                    return Ok(());
                };
                saved
            } else {
                let mut restart = false;
                let mut batches = None;
                let mut flags = args[1..].iter();
                while let Some(arg) = flags.next() {
                    match arg.as_str() {
                        "--restart" if !restart => restart = true,
                        "--batches" if batches.is_none() => {
                            batches = Some(flags.next().ok_or("--batches requires a count")?.parse::<u32>()?);
                        }
                        _ => return Err("usage: dedupfs scrub [--status | [--restart] [--batches N]]".into()),
                    }
                }
                Scrub::run(&store, restart, batches.unwrap_or(1))?
            };
            println!(
                "scrub: {} through={} end={} verified={} removed={} failed={}",
                if progress.complete() { "complete" } else { "paused" },
                progress.through, progress.end, progress.verified, progress.removed, progress.failed
            );
            if progress.failed != 0 {
                return Err(format!(
                    "pack verification failed, last error: {}. Run fsck --verify-packs for a full check",
                    progress.last_error.as_deref().unwrap_or("unknown")
                ).into());
            }
        }
        "fsck" => {
            let mut fix = false;
            let mut verify_packs = false;
            let mut verify_stats = false;
            for arg in args.iter().skip(1) {
                match arg.as_str() {
                    "--fix" => fix = true,
                    "--verify-packs" => verify_packs = true,
                    "--verify-stats" => verify_stats = true,
                    other => {
                        return Err(format!(
                            "unexpected argument {other:?}; usage: dedupfs [--store <dir>] fsck [--fix] [--verify-packs] [--verify-stats]"
                        )
                        .into());
                    }
                }
            }
            let store_dir = discover_store(explicit_store.as_deref())?;
            if verify_stats {
                DedupStore::verify_stats_readonly(&store_dir)?;
                println!("statistics verified");
                if !fix && !verify_packs {
                    return Ok(());
                }
            }
            let store = DedupStore::open(&store_dir)?;
            let sum = store.fsck_with_options(fix, verify_packs)?;
            println!(
                "fsck ({}): scanned {} files ({} chunk refs, {} stored chunks)",
                if fix { "fix" } else { "check" },
                sum.files_scanned,
                sum.chunk_refs_counted,
                sum.total_chunks,
            );
            println!(
                "  missing_chunks={} corrupt_chunks={} mismatched_refcounts={} orphan_chunks={} pack_accounting_diffs={}",
                sum.missing_chunks,
                sum.corrupt_chunks,
                sum.mismatched_refcounts,
                sum.orphan_chunks,
                sum.pack_accounting_diffs,
            );
            if fix {
                println!("  repaired={} pack_accounting_fixed={}", sum.fixed, sum.pack_accounting_fixed);
            }
            if verify_packs {
                println!("  verified_chunks={}", sum.verified_chunks);
            }
            if sum.missing_chunks > 0 || sum.corrupt_chunks > 0 {
                return Err(format!(
                    "fsck found {} missing and {} corrupt chunk(s)",
                    sum.missing_chunks, sum.corrupt_chunks
                )
                .into());
            }
        }
        "mounts" => {
            println!("{}", serde_json::to_string_pretty(&fs_dedup::list_active_mounts())?);
        }
        "mount" => {
            let mut opts = MountOptions {
                meta_mode: Default::default(),
                cache_bytes: DEFAULT_CACHE_BYTES,
                dedup_interval_secs: 60,
                dedup_idle_secs: 30,
                info_timeout_ms: 5000,
                post_cleanup_when_modified_only: false,
                net: false,
                auto_gc: None,
                mount_manager: false,
                unc_prefix: None,
            };
            let mut daemon = false;
            let mut pos: Vec<String> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "-d" | "--daemon" | "--detach" => {
                        daemon = true;
                        i += 1;
                    }
                    "--auto-gc" | "--no-auto-gc" => {
                        opts.auto_gc = Some(args[i] == "--auto-gc");
                        i += 1;
                    }
                    "--mount-manager" => {
                        opts.mount_manager = true;
                        i += 1;
                    }
                    "--net" => {
                        opts.net = true;
                        i += 1;
                    }
                    "--meta-mode" => {
                        opts.meta_mode = args.get(i + 1).ok_or("--meta-mode requires sqlite or resident")?.parse()?;
                        i += 2;
                    }
                    "--fast-read" => {
                        opts.info_timeout_ms = u32::MAX;
                        i += 1;
                    }
                    "--post-cleanup-modified-only" => {
                        opts.post_cleanup_when_modified_only = true;
                        i += 1;
                    }
                    "--unc" => {
                        let raw = args.get(i + 1).ok_or("--unc requires \\server\\share")?;
                        opts.net = true;
                        opts.unc_prefix = Some(raw.clone());
                        i += 2;
                    }
                    "--cache" => {
                        let raw = args.get(i + 1).ok_or("--cache requires a size")?;
                        opts.cache_bytes = parse_size(raw)? as usize;
                        i += 2;
                    }
                    "--dedup-interval" => {
                        opts.dedup_interval_secs =
                            args.get(i + 1).ok_or("--dedup-interval requires seconds")?.parse()?;
                        i += 2;
                    }
                    "--dedup-idle" => {
                        opts.dedup_idle_secs =
                            args.get(i + 1).ok_or("--dedup-idle requires seconds")?.parse()?;
                        i += 2;
                    }
                    "--info-timeout" => {
                        let raw = args
                            .get(i + 1)
                            .ok_or("--info-timeout requires milliseconds or `infinite`")?;
                        opts.info_timeout_ms = if raw.eq_ignore_ascii_case("infinite")
                            || raw.eq_ignore_ascii_case("inf")
                            || raw == "-1"
                        {
                            u32::MAX
                        } else {
                            raw.parse()?
                        };
                        i += 2;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown option {other:?}").into());
                    }
                    other => {
                        pos.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            if pos.len() != 1 && pos.len() != 2 {
                return Err(
                    "usage: dedupfs [--store <dir>] mount [ws] <mount_point> [-d|--daemon] [--auto-gc | --no-auto-gc] [--net | --mount-manager] [--unc \\server\\share] [--cache 256M] [--dedup-interval 60] [--dedup-idle 30] [--info-timeout 5000|infinite] [--meta-mode sqlite|resident] [--fast-read] [--post-cleanup-modified-only]"
                        .into(),
                );
            }
            opts.checked_point(std::path::Path::new(pos.last().unwrap()))?;
            let store_dir = discover_store(explicit_store.as_deref())?;
            let (ws, mount_point) = if pos.len() == 1 {
                let resolved = opts.ensure_workspace(&store_dir)?;
                (resolved, PathBuf::from(&pos[0]))
            } else {
                (pos[0].clone(), PathBuf::from(&pos[1]))
            };
            let _ = DEFAULT_PACK_TARGET_BYTES;
            if daemon {
                let summary = spawn_daemon_mount(&store_dir, &ws, &mount_point, &opts)?;
                println!("{summary}");
            } else {
                run_mount(&store_dir, &ws, &mount_point, opts)?;
            }
        }
        "umount" => {
            let mount_point = args
                .get(1)
                .ok_or("usage: dedupfs umount <mount_point> [--force]")?;
            let force = args.iter().skip(2).any(|a| a == "--force");
            let reply = request_umount(&PathBuf::from(mount_point), force)?;
            println!("{reply}");
        }
        other => return Err(format!("unknown command {other:?}; run `dedupfs --help`").into()),
    }
    Ok(())
}

fn push_unique(list: &mut Vec<String>, pat: &str) {
    if !list.iter().any(|x| x.eq_ignore_ascii_case(pat)) {
        list.push(pat.to_owned());
    }
}

// The CLI runs exactly one command. Keep the token alive until process exit, including
// when a second Ctrl+C arrives while the first request is still draining I/O.
#[cfg(windows)]
fn handle_import_interrupt(control: fs_dedup::ImportControl) {
    static JOB: std::sync::OnceLock<fs_dedup::ImportControl> = std::sync::OnceLock::new();
    extern "system" fn interrupt(signal: u32) -> i32 {
        if signal > 1 { return 0; }
        if let Some(job) = JOB.get() {
            job.cancel();
        }
        1
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: extern "system" fn(u32) -> i32, add: i32) -> i32;
    }
    let _ = JOB.set(control);
    // SAFETY: process-lifetime callback using only a static atomic cancellation token.
    if unsafe { SetConsoleCtrlHandler(interrupt, 1) } == 0 {
        eprintln!("could not register Ctrl+C handler: {}", std::io::Error::last_os_error());
    }
}

fn main() {
    #[cfg(windows)]
    fs_dedup::run_helper_if_requested();
    if let Err(err) = run() {
        eprintln!("dedupfs: {err}");
        std::process::exit(1);
    }
}
