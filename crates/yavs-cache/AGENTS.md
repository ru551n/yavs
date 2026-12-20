# AGENTS.md: yavs-cache

Read the root `AGENTS.md` first. This file is for an agent about to change `crates/yavs-cache`.

## 1. Purpose and boundaries

- The store of the compilation cache (`docs/decisions.md` "Compilation cache", #407): a [`Key`]
  (sha256 over everything an entry depends on, built with `KeyBuilder`) maps to a byte string in
  `<library dir>/yavs-cache/<kind>-<key>.img`. Atomic writes, validation of everything read,
  a size limit that does not churn (`MAX_BYTES`, `STALE_AFTER`, `IN_USE`), `Store::clean`. The compiled code of the compiled tier has a
  store of its own in the subdirectory `obj/` (`Store::objects_of_library`, #505). The machine code of cycle mode's regions has one in `cycle/` (`Store::cycle_of_library`).
- Does not: know VHDL, `Db`, or when to cache (`crates/yavs/src/cache.rs` decides; `yavs-sem`
  `image.rs` makes the bytes), lock anything (but `Store::make`, a hold on making one entry), or ever fail a run: a write error is silent (`YAVS_LOG=debug`
  notes it), a bad read is a miss.
- Depends on: `sha2`, `twox-hash`, `memmap2`. Called by: `yavs`.

## 2. Map

| File | Responsibility |
|---|---|
| `src/lib.rs` | `build_id`, `Key`, `KeyBuilder`, `Store` (`of_library`, `objects_of_library` with the `OBJ_*` limits, `cycle_of_library` with the `CYCLE_*` limits, `get`, `put`, `note`/`noted`: an empty `.seen` file that says a caller wanted an entry once, newest `MAX_NOTES` kept (one new note in 64 looks, trimmed once 64 past it), room on demand (`room`, `make_room`, `needs_sweep`: names are counted first, once per `Store` and process, then one per put: a batch of 250 puts listed a growing directory 250 times, #747; entries other processes add meanwhile are seen by the next sweep, so the limits are soft by their puts; a put creates the directory only when the file create fails, writes header and payload in two writes, sizes and ages only at `MAX_ENTRIES`, before a big entry, or every 5 s via `.swept`, which is not empty while the directory is full: a full directory is then not listed or swept again until the next 5 s, and a sweep at `MAX_ENTRIES` frees a sixteenth of it (`BATCH_DIV`) and keeps the count it ends with, #1161; `max_entries`), `clean`), entry header (magic, format, key, length, payload xxh3 checksum), `Entry` (the payload of a validated entry, mapped from the file: it implements `AsRef<[u8]>`, so it becomes a `yavs_diag::Buffer` and readers keep ranges of it), tests |
| `src/map.rs` | Maps an entry file (reads it where mapping is not possible; one `fstat`, for the length and the age; `refresh`: the entry's time is set only when it is older than `TOUCH_AFTER`, on Unix through the open file, not through a second open for writing, #426, on Windows through a second open with the right to set attributes only, not to write), `trim_heap` (`malloc_trim`), `huge_heap` (transparent huge pages on the heap at start, #556, `docs/decisions.md` "Huge pages for the heap"; reads the mode of the system with one `read`; starts the `yavs-hugepoll` thread that marks each later `brk` step, "The rest of the heap"; off for `YAVS_HUGE_HEAP=0` and when the user tunes `top_pad`, `trim_threshold`, `mmap_threshold` or `hugetlb`); the only `unsafe` in the crate |

## 3. Design decisions that bind this module

| Decision | Why | Source |
|---|---|---|
| Every key mixes in `FORMAT` and `build_id()` (version, hash of all sources made by `crates/yavs/build.rs`, executable size, `YAVS_CACHE_SALT`; mtime without the hash); stage keys also hold the optimiser switches (`crates/yavs/src/cache.rs` `stage_key`) | An entry never outlives the code or the switches that made it | `docs/decisions.md` "Build and switch fingerprint" (#491) |
| Entry = header + payload, verified (magic, format, key echo, exact length, xxh3 checksum) before use | A truncated or damaged file is a miss, not a wrong result; xxh3 because sha256 of a 10 MB image cost as much as reading it (#426) | same |
| Writes of the stage entries (`of_library`): temporary file in the same directory, then `rename`; no lock | Concurrent runs never see half an entry; readers need no lock | same |
| The analysed-unit store and the compiled-code store (`direct`) create an entry under its own name (`create_new`), no temporary file and rename, on every platform (Windows and `obj/` too since 2026-11-13); a name that exists (cut short, another run's, or an older version of an entry rewritten under its key) falls back to the rename. `payload_len` checks the header's length against the file size | A cold call makes a hundred or more small entries and a rename was a twentieth of its cycles; on Windows each file operation more is one more scan of a real-time antivirus, which made a cold suite at `-p 16` up to twice as slow; a reader that meets a half-written entry finds length or checksum wrong, which is a miss (#747, `docs/decisions.md` "Batched analysis", "Fewer file operations per cache entry"); `tests/processes.rs`: six processes on one store, writers killed at any point | #747 |
| A read refreshes an entry's time only when it is older than `TOUCH_AFTER` (2 s) | A suite reads the same entries again and again, each refresh was a system call (on Windows a second open for writing); an entry in use then looks unused for at most 2 s longer than it is, a fifth of `IN_USE` | `docs/decisions.md` "Fewer file operations per cache entry" |
| `put` of the bytes an entry already holds (read back, checksum checked, compared) writes nothing: no temporary file, no rename, only the time refresh of a read (user, 2026-11-13; `a_put_of_the_same_bytes_writes_nothing`) | A store of a list with nothing new in it is no file operation, in every caller | same |
| `put` never returns an error to the caller | The cache can only make a run faster | same |
| At the limit, by modification time, which `get` refreshes: entries unused for `STALE_AFTER` (an hour), oldest first; then entries unused for `IN_USE` (10 s), most recently used first; with neither the new entry is not stored, unless it replaces one | Least recently used over a suite larger than the limit removes each entry just before its next read: every entry written, none read (#1027). Refusing new entries instead (tried) loses the reuse between test cases of a design that does not fit, and made a first run 19 percent worse. A bigger limit alone moves the cliff. Far over the limit a later run stays dearer than the first, because the test runner reorders it; three changes to this policy were measured and made it no better | `docs/decisions.md` "Size of the compilation cache" (#1027), "A suite far over the limit" (#1034) |
| Analysed units in `units/` (`Store::units_of_library`, `UNIT_MAX_ENTRIES` 16384, `UNIT_MAX_BYTES` 512 MiB); a read does not refresh the entry's time; `clean` removes them too | One entry per design unit of a library, a hundred read per call (#537) | `docs/decisions.md` "Analysed-unit cache" |
| Compiled code in `obj/` under limits of its own (`OBJ_MAX_ENTRIES` 65536, `OBJ_MAX_BYTES` 256 MiB: the bytes bind first); a sweep there removes the indexes (`OBJ_LAST`: the run-to-run profile, the list of compiled functions, the routes) only when the other entries are not enough; `clean` of the library's store removes it too | One small object per compiled module would otherwise push the stage entries out; at 16384 entries one large design run in three modes swept out the indexes of the mode run before, and its next run started over as a first run | `docs/decisions.md` "Compiled code in the compilation cache" (#505), "The compiled code's store: bytes bind, indexes go last" |
| Cycle mode's machine code in `cycle/` under limits of its own (`CYCLE_MAX_BYTES` 4 GiB, `CYCLE_ENTRIES_PER_MIB` 8, `Store::with_limits` from `YAVS_CYCLE_CACHE_MIB`; `Store::pressed` when a put was refused or a sweep removed an entry used within `PRESSED_WITHIN`, a day), written as `obj/` is (`direct`); `clean` removes it too | About 2.7 MB per design and generics of a large region (`cnn_accel_top`), about 90 of them in one test bench: in `obj/` it would push the compiled tier's code out | `yavs-cycle` `codegen.rs` |
| `Store::make` takes the making of an entry as an exclusive OS lock (`File::try_lock`) on `<kind>-<key>.lock`, held by the returned `Making` until it is dropped (the file is removed first, then closed); `Store::wait_made` polls a shared lock on it every 2 ms up to a limit. A store that cannot be written gives a hold that holds nothing. `Store::claim` (a `.making` file and a time limit) stays for the entries whose runs go on without waiting (prefix images, library stages) | A killed maker must not keep the waiting runs for a time limit: the kernel drops the lock with the process (`tests/processes.rs` `a_killed_maker_releases_its_waiters`) | `docs/decisions.md` "One maker of a closure's entries, the others wait" (branch only) |
| An entry is mapped, validated before use, and never written in place | No read and no copy of a 7 MB image; a mapping stays valid when the name is replaced or removed (Unix) | `docs/decisions.md` "Zero-copy cache entries" |

## 4. Invariants and pitfalls

- Bump `FORMAT` when the header layout changes. A change of the payload type is covered by `build_id`.
- Key parts are length-prefixed (`KeyBuilder::part`): never concatenate before hashing.
- Windows: `rename` over an entry another process has open or mapped fails; the writer drops its temporary
  file and the existing entry (same key, same meaning) stays. A prune cannot remove a mapped entry either (ignored).
- Never write to an entry file in place or truncate one: a run may hold it mapped (a damaged file is found when
  `get` validates it, not later). `unsafe` stays in `map.rs`.

## 5. How to work here

```sh
cargo test -p yavs-cache
cargo test -p yavs --test cache      # the end-to-end gate
```

- No diagnostic codes (`E0123` of `yavs cache clean` is the CLI's).

## 6. Coordination

- #407 (all stages). Kinds in use: `sem` (analysis image, `crates/yavs/src/cache.rs`), `pre` (the analysis of the first files of a closure, shared by closures that start alike) and `low` (lowered run-time packages, `yavs-elab` `pkgcall::package_lowerer` through `yavs_sem::StageCache`) and `ecall` (results of pure elaboration-time calls, one entry per closure, `yavs-elab` `callcache.rs`, #539) and `ir` (the lowered design with the optimised copies of the functions earlier runs called, `yavs-elab` `sim.rs` `LoweringKey`, #479) and `pdec` (the interpreter's predecoded code of the functions earlier runs of a cached program ran, keyed by the program's identity, `yavs-interp` `pdec.rs`, stored at the end of a run by one run at a time, `make_or_wait`; branch only) and, in the cache of the library of a prefix's last file, `lib`, `libopt` and `libinit` (the lowered library, its optimised functions and the initial state of its packages, `yavs-elab` `libstage.rs`); `Store::claim` keeps parallel runs from all making one big entry; a directory keeps at most `MAX_BYTES` (4 GiB) of entries beside `MAX_ENTRIES` (65536, a guard). Stage 3, compiled code (#505): in `obj/`, the Cranelift tier's `clif` (one function), `clifpre` (one small entry per function, naming a `clif` entry before the body is made) and `route` (one per program, #1035) (`yavs-clift` `cache.rs`), and `prof` (the run-to-run profile of `--tier=auto`, `yavs-rt` `profile.rs`), and, in `cycle/`, `cycle` (the machine code of one function of a cycle region, `yavs-cycle` `codegen.rs`, under Cranelift's key of the function). The `obj` kind of the removed LLVM tier (`objcache.rs` of the old `yavs-llvm`, one object file per module) is no longer written; an old entry ages out.
