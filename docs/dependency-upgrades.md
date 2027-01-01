# Dependencies

When a package may come in, how to take an upgrade in this repo, and why some
upgrades are not ordinary. `.github/dependabot.yml` points here.

## Before you add a package

A package is code that other people change and that runs with all rights of the
node, together with every package it brings along. So there are few. Take the
first of these that does the job:

1. the standard library;
2. a package that is already in the tree;
3. a small piece of our own code with tests. The subscriber to the feeds of the
   Bitcoin Cash node, `p2poolv2_lib/src/utils/zmq_feed.rs`, is one: it took the
   place of 23 packages, a C++ library among them;
4. a new package, with `default-features = false` and only the features in use.

Cryptography, TLS, consensus rules and the database stay with well-kept
packages. Our own version of those is the greater risk.

The pull request says why the package is needed and how many it brings into the
node. This counts them, before and after:

```sh
cargo tree --locked -p p2poolv2_node -e normal,build --prefix none --no-dedupe \
  | awk '!/\(\//{print $1, $2}' | sort -u | wc -l
```

A package goes out in the change that stops using it. One that brings many
others for a few lines of use is worth replacing.

`p2poolv2_tools/tests/dependencies.rs` holds this in place: code has to use
every declared package, `test-utils` stays out of the programs, and
`Cargo.lock` has an upper limit, which only the pull request that needs more
raises.

## Routine upgrades

Semver-compatible bumps arrive as one grouped Dependabot PR each week. Majors
for most crates also arrive as Dependabot PRs. For either, the bar is the
standard gate:

```sh
just preflight        # fmt, clippy --workspace --all-targets --all-features, tests
just deny             # licences, duplicate versions, sources -- blocking in CI
just advisories       # RustSec advisories -- non-blocking in CI, informational
```

The fuzz targets have a lock file of their own, and CI refuses one that does not
fit. After a change to the packages of `p2poolv2_lib` or of a crate it uses:

```sh
cargo metadata --format-version 1 --manifest-path p2poolv2_lib/fuzz/Cargo.toml > /dev/null
```

`cargo build --workspace --release` is worth adding when the change touches
anything with C sources or unwinding behaviour: the release profile sets
`lto = "fat"`, `codegen-units = 1` and `panic = "abort"`.

## Upgrades that are not routine

Four crates are in the Dependabot `ignore` list. Merging one of these without
coordinating a release breaks the network or the on-disk store, so they are
migrated by hand.

| Crate | Why |
|---|---|
| `libp2p` | p2p wire protocol. Nodes on different majors may negotiate the transport and then fail, which presents as a sync or peer-scoring bug rather than a version mismatch. |
| `rocksdb` | on-disk format and the merge operator contract. |
| `bitcoin` | consensus serialization, which is both the p2p wire format and the RocksDB key encoding. Ignored at **minor** too, because 0.32 -> 0.33 is semver-minor under cargo's 0.x rules. |
| `bitcoinconsensus` | script validation. |

For these, the gate above is necessary but not sufficient. Add:

1. **The sim swarm**, which is the only automated coverage of reconnection,
   catch-up and partition recovery:
   ```sh
   NODE_COUNT=10 cargo sim nightly all
   ```
   `restart-delayed` is the scenario that matters most: it takes a node down
   past the 300s tip-age threshold. Check `verify_chain: PASS (10/10)` in the
   summary, which validates every node's store, not just that the nodes stayed
   up.
2. **A testnet4 soak** before tagging a release. At least 48 hours on a fresh
   chain with two upgraded nodes, watching share propagation, peer count,
   memory and store size. The sim runs no-PoW against regtest, so it cannot
   catch what only shows up under real proof-of-work over time.

## Deliberately held back

Nothing at present. A package that has to wait gets a comment above its line in
the root `Cargo.toml` with the reason and what ends it.

Advisories that cannot be fixed here are listed in `deny.toml`, each with the
upstream blocker and the condition for removing the entry. An ignore list
without removal conditions becomes permanent.

## Things that have bitten us

- **A local build may not use the vendored RocksDB.** With `ROCKSDB_LIB_DIR`
  set, `librocksdb-sys` links the library it finds there, so local testing
  exercises a different engine version than CI ships. Check the store `LOG`
  for `RocksDB version:` and compare against the `librocksdb-sys` version, or
  verify in the container instead.
- **RocksDB changes its default compression.** It writes LZ4 since 11.5.0 and
  wrote Snappy before, and a store holds both until its old files are rewritten.
  The build has these two and no other. Before an upgrade look at
  `ColumnFamilyOptions` for a new default; the store tests open one of each.
- **`--help` is not a smoke test.** The reqwest 0.13 upgrade left the container
  unable to construct an HTTP client at all, because rustls loads the platform
  trust store at construction and the runtime image had no `ca-certificates`.
  `--help` never builds a client, so it passed. Run an actual node.
- **`taiki-e/install-action` selects the tool from the git ref.** Pinning it by
  SHA silently breaks that; pass `with: tool: <name>` as well.
- **`publish = false` in `[workspace.package]` only applies where a member opts
  in** with `publish.workspace = true`. It also hides packages from cargo-dist,
  which then needs `dist = true` in that package's `dist.toml`.
- **A new transitive dependency can break unrelated code.** config 0.15 pulls
  `winnow`, whose `impl AsRef<BStr> for [u8]` made several `.as_ref()` calls
  ambiguous in the store.
- **Environment overrides use `__`** between a config section and its key. A
  single underscore cannot address a field whose own name contains one, and the
  override is silently discarded rather than reported. See the `env_override`
  tests in `p2poolv2_config`.
