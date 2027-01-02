This file provides guidance to AI coding agents working with code in this repository.

## Project overview

P2Poolv2 is a peer-to-peer Bitcoin mining pool where miners coordinate
directly without centralized operators. Miners submit shares via
Stratum, which form a DAG-based share chain with uncle support. Payouts
are calculated via PPLNS and paid directly from coinbase transactions.

Project name is P2Poolv2 (no whitespace). Rust edition 2024, minimum
rust-version 1.89.

## Languages (Bitcoin Cash fork)

All code is Rust. CSS and HTML are allowed for styling only: the
dashboard's pages are rendered by Rust and load no script, and the WASM
dashboard's only JavaScript is the loader `wasm-bindgen` generates. Don't
add hand-written JavaScript, TypeScript, Python or shell tools. Developer
tools (sim harness, mock bitcoind, log analysers, load-test drivers) are
binaries in `p2poolv2_tools`; see `docs/tooling.md`. Shell is allowed only
as glue: CI `run:` steps, the Docker workflow's helper scripts and the
bitcoind image's entrypoint.

There is no exception: the SAFA covenant tool, once Node and Libauth, is
the Rust crate `p2poolv2_safa` on libauth-rs's Bitcoin Cash 2026 VM.

## Branches and releases (Bitcoin Cash fork)

This fork, `CyberAshven/BitcoinCash-p2poolv2`, has two branches:

- `alpha` is for development. Commit to it, or open a pull request into
  it. Open pull requests on the fork, never on upstream:
  `gh pr create --repo CyberAshven/BitcoinCash-p2poolv2 --base alpha`.
  Upstream `p2poolv2/p2poolv2` merges go into `alpha` too.
- `main` is the release branch and the default branch. It moves only when
  a release is cut:
  1. Refresh the built-in trusted share in `p2poolv2_config/src/lib.rs`
     (`BUILTIN_TRUSTED_SHARE_CHIPNET`, and `BUILTIN_TRUSTED_SHARE_MAINNET`
     once mainnet starts) to a confirmed share with at least 8,640 shares
     on top of it (read from `GET /trusted_share` on a node you trust),
     with a header timestamp no older than 7 days, at a height with one
     share only (`GET /dag`): a second one with a share on top of it makes
     a node refuse honest peers. The release workflow
     refuses a built-in trusted share older than 7 days. Right after a flag
     day no share of the new chain is deep enough: the constant stays `None`,
     and the workflow lets a release go without one for 7 days after
     `CHIPNET_SHARE_CHAIN_STARTED`. The release after that sets one again,
     with the `STORE_FORMAT_VERSION` of its chain as `store_format`. After
     mainnet starts, cut a release with a mainnet share hash on day 2 or 3,
     and another after two weeks.
  2. Merge `alpha` into `main`. The pull request for it also builds the
     node on the four machines that build a release ("Release platforms"):
     Ubuntu 22.04 on x64 and ARM, macOS and Windows. No other check
     compiles it there. Wait for all four: a failed build after step 4
     leaves old and new files mixed on the release page.
  3. Move the annotated `v0.0.1-alpha` tag to that `main` commit.
  4. Force-push the tag. CI then rebuilds and replaces every release
     file: Linux, macOS, Windows and the Docker image.
  5. After the tag push, "Release Sign" signs the release once both
     release workflows succeed. The previous `SHA256SUMS.txt.sigstore.json`
     stays on the release after a tag move, so finding it there proves
     nothing. Confirm that the Release Sign run for the new commit uploaded
     it: the `updated_at` of that asset is later than the start of the
     Release run for the new commit. Or run the `cosign verify-blob` and
     `sha256sum -c --ignore-missing` checks from the README against the
     files on the release now.
  6. If "Release Windows" fails, re-run the failed jobs of that push run
     (`gh run rerun <run-id> --failed`), then dispatch Release Sign
     (`gh workflow run release-sign.yml --ref main -f tag=v0.0.1-alpha`).
     A new `workflow_dispatch` run of "Release Windows" does not help: the
     signer counts only push runs.
  7. Correct the text of the release page: the date, the `main` commit, what
     is new and how to update. CI replaces the files and leaves the text as
     it is. Say there when the last release cannot open the store any more
     after the update. A new entry in `store/column_families.rs` is enough
     for that, also with the same store format number.

Raise `.github/release/min-pickaxe.txt` when a change needs a newer
Pickaxe (config keys or CLI flags Pickaxe writes).

Both branches keep version `0.0.1-alpha` and the fork's `homepage` and
`repository` links. Don't cut new versions before the beta. If new
workspace crates arrive, run `cargo update --workspace --offline` so
`Cargo.lock` gives them the alpha version.

## Skills (Bitcoin Cash fork)

Skills live in `.agents/skills/`, each linked from `.claude/skills/`.
Besides upstream's `nl-outlines`, this fork has:

- `bch-not-btc` -- check each Bitcoin assumption against Bitcoin Cash's
  rules before porting code or choosing a limit
- `bch-node-agnostic` -- code that talks to the node works on BCHN, BCHD
  and Knuth alike
- `bch-share-chain-rules` -- what a share-chain rule change is, and how it
  is explained, agreed, tagged and rolled out
- `bch-e2e-evidence` -- prove a behaviour change with a run before and
  after it
- `bch-upstream-sync` -- look upstream first, and bring its changes in by
  merge or cherry-pick
- `supply-chain-guard` -- scan any branch, PR head, package or download
  not written in the session, and every commit and push, for injected
  loaders before anything runs; a hit stops the work

Read the matching skill before working in its area. A new skill gets its
own directory and a relative link, `.claude/skills/<name>` ->
`../../.agents/skills/<name>`. Where git checks links out as text files
(Windows without `core.symlinks`), add the link to the index directly:
`git update-index --add --cacheinfo 120000,$(printf '../../.agents/skills/<name>' | git hash-object -w --stdin),.claude/skills/<name>`.

## Build and test commands

```sh
cargo build --workspace                     # Use --workspace unless working on a single crate.
cargo nextest run --workspace               # always use nextest, not cargo test
cargo nextest run --workspace test_name     # single test by name substring
cargo nextest run -p p2poolv2_lib           # single crate
cargo clippy --workspace --all-targets      # must pass with zero warnings
cargo fmt --all -- --check                  # must pass
cargo bench -p p2poolv2_lib --bench pplns_window --features test-utils
cargo build -p p2poolv2_sim --features sim  # sim binary
```

A task is not done until `cargo clippy --workspace --all-targets` and
`cargo fmt --all -- --check` both pass cleanly (no new warnings, zero
errors).

## Architecture docs

Read `docs/architecture/` when working in the relevant area:

- `share-processing-pipeline.md` -- emission through validation,
  organization, and P2P broadcast
- `async-flow.md` -- worker tasks, channel topology, backpressure
- `store-schema.md` -- RocksDB column families, key encoding, merge ops
- `store-architecture.md` -- read/write separation, StoreWriter thread
- `pruning.md` -- two-zone validation, output expiry, and block body
  pruning (derived boundaries, pruner, reorg depth limit, decisions)
- `payout-distribution.md` -- how a found block's coinbase is split:
  anchor, maturity skip, PPLNS window, uncle weighting, cuts, and the
  depths sized by `PAYOUT_DEPTH`
- `metrics.md` -- Prometheus exposition, metric sources, Grafana panels
- `address-format.md` -- share chain address encoding, parser rules,
  test vectors, and how a miner supplies one over stratum
- `mine-on-bitcoin-chain.md` -- bitcoin prevhash handling: share
  messages carry bitcoin headers (outside the share hash), and a share is
  paid only if its bitcoin prev is within one block of the paying share's
  bitcoin chain (a payout validity rule)

Also: `docs/simulation/` (sim feature), `docs/difficulty_adjustment/`
(ASERT algorithm).

Never infer architecture from filenames alone. Read the relevant architecture document first.

## Share-chain docs stay current (Bitcoin Cash fork)

Two sets of docs describe the share chain, and both MUST change in the same
pull request as the code they describe:

- `docs/sharechain/` -- the rules in plain words, and `rule-history.md`
  for every rule tag and flag day.
- `docs/porting/` -- the specification other pool software (C, C++, C#,
  JavaScript) implements to be a compatible peer, with machine-readable
  test vectors in `docs/porting/vectors/`.

A change needs a docs update when it changes anything a compatible peer
must match or a miner is paid by: share or header validation and its
outcomes (drop, disconnect, Invalid, Recoverable), the wire format or a
message limit, difficulty (share ASERT, band, weak target, block nBits
checks), fork choice, the coinbase layout or commitment, PPLNS and cuts,
the protocol string, sync and relay behaviour a peer relies on, or a
per-peer limit. Then:

1. Update the rule's page under `docs/sharechain/` and, for a rule tag or
   flag day, `rule-history.md` and the CHANGELOG
   (`.agents/skills/bch-share-chain-rules/SKILL.md`).
2. Update the matching section of `docs/porting/spec/` (each rule cites
   `path:line`; fix the citations the change moves) and the section's
   "Open questions".
3. If bytes or arithmetic change, update `docs/porting/vectors/*.json`.
   The `porting_vectors` / `*_vector_*` tests load those files, so a
   changed encoding fails the tests until the vectors and the spec tables
   agree with the code. Never change a vector to make a test pass without
   updating the spec text that explains it.
4. Bump the "Source of truth" commit at the top of each spec section you
   checked.
5. If the protocol string changes (a rule tag segment), a share version is
   added (`MAX_SUPPORTED_SHARE_VERSION`) or the message version rises
   (`BCH_MESSAGE_VERSION`, `BCH_MIN_MESSAGE_VERSION`), add a row to
   "Porting spec versions" in `rule-history.md`: the next
   `sharechain-spec-N`, what changed, and what a port changes (sections,
   vectors, extensions). Until mainnet starts there is one share version: a
   new rule goes into version 1 by a flag day. From then on it is the next
   share version, which the vote activates and which keeps the rule
   tag (`a_share_version_from_the_vote_keeps_the_rule_tag`). A message
   change raises the message version, never the message tag. After the
   pull request merges, the maintainer tags the merge commit on `alpha`
   with that name, so other pool software can pin it
   (`docs/porting/README.md`, "Keeping up with rule changes").

The Stratum V2 extensions a P2Pool node speaks (`0x0001`, `0x0002`,
`0x4D4D`, `0x4C54`, `0x5052`) are mandatory for other pool software in the
roles `docs/porting/bch-sv2-extensions.md` lists. A change to any one's
messages, negotiation or grant rules updates its own page
(`docs/architecture/`, `docs/bch-auxpow.md` or `docs/miner-options.md`) and
that porting page in the same pull request.

The `Share-chain docs` workflow fails a pull request that touches the
share-chain code without touching `docs/sharechain/` or `docs/porting/`.
A pure refactor, performance change or log change takes the label
`share-chain-docs-unaffected` instead; the reviewer confirms it from the
diff.

## Workspace crates

| Crate | Purpose |
|---|---|
| `p2poolv2_lib` | Core library: shares, P2P, stratum, storage, validation, accounting |
| `p2poolv2_node` | Main binary: builds and runs the full node |
| `p2poolv2_cli` | CLI utilities: share queries, address generation, auth signing |
| `p2poolv2_api` | REST API + WebSocket server (axum) |
| `p2poolv2_chart` | The Blocks chart of both dashboards: counts blocks by operator and lays out the ring; no dependency |
| `p2poolv2_config` | TOML config parsing with phantom-type state machine (Raw -> Parsed) |
| `p2poolv2_wallet` | Share chain address type: bech32m over a witness v1 (P2TR) output key, HRP `p2pool`/`tp2pool`/`sp2pool`/`rp2pool` |
| `p2poolv2_tests` | Integration tests (multi-node P2P, stratum, API) |
| `p2poolv2_sim` | No-PoW load-test simulation binary (feature-gated with `sim`) |
| `p2poolv2_tools` | Developer tools: sim swarm harness (`cargo sim`), mock bitcoind, log analysers, the SV2 CPU miner; see `docs/tooling.md` |
| `bitcoindrpc` | JSON-RPC 1.0 client for Bitcoin Core |
| `p2poolv2_tui` | Terminal UI for a Bitcoin Cash node and its BCHN, ported from upstream's PDM; AGPL-3.0-or-later, as PDM is |
| `p2poolv2_safa` | SAFA AuxPoW covenant tool (`cargo safa`): compiles the covenant and checks claims in libauth-rs's BCH 2026 VM; AGPL-3.0-or-later; see `p2poolv2_safa/README.md` |

## Key entry points in p2poolv2_lib

Most modules are discoverable by name; these are the non-obvious ones:

- `node/actor.rs` -- NodeActor: main event loop driving libp2p swarm
  and orchestrating all workers
- `shares/handle_stratum_share.rs` -- converts a stratum Emission into
  a ShareBlock; the bridge between stratum and the share chain
- `store/writer/` -- all RocksDB writes are serialized through a
  dedicated OS thread; reads bypass it
- `store/organise/` -- candidate/confirmed chain indexing, reorg logic,
  WriteBatch atomicity
- `shares/chain/chain_store_handle.rs` -- async trait over chain ops;
  the seam used for mocking in tests

## Domain concepts

- **Share chain**: DAG of share blocks with parent + uncle references.
  Uncle is an ancestor (not sibling) that is NOT on the confirmed chain.
- **Candidate chain**: best-work chain of share headers, updated on
  each new header
- **Confirmed chain**: subset of candidate chain promoted after block
  validation
- **Emission**: a stratum share submission packaged for the node
  pipeline (defined in `stratum/emission.rs`)
- **Two miner addresses**: a share header carries both. Never derive one
  from the other, and never substitute one for the other.
  `miner_bitcoin_address` (`bitcoin::Address`) receives the PPLNS payout
  from a found block's coinbase; `miner_address`
  (`p2poolv2_address::Address`, stored as a `WitnessProgram`) owns the
  share coinbase output and must be spend-capable, because shares are
  traded and the share chain runs real script validation.
- **ASERT**: difficulty adjustment algorithm for share target
- **PPLNS**: pay-per-last-N-shares payout scheme
- **Pool modes**: P2Poolv2 (sharechain PPLNS) vs Hydrapool (time-window
  PPLNS). Hydrapool's code stays as upstream has it, but the config refuses
  `mode = "hydrapool"` at startup on every chain: no node can turn it on.

## Testing

- Set mock expectations inline in each test -- no mock setup helpers.
  This keeps each test self-contained and readable.
- Test helpers belong in `test_utils` module only if they are generic
  and reusable. No helpers local to a test module -- they inevitably
  diverge and hide setup differences between tests.
- **No loops over collections in tests.** Do not iterate a table of
  cases inside a test. Write each case as its own `#[test]` with a name
  that says what it covers, or as explicit sequential assertions.
  Looping adds indirection to read, hides which case failed, and lets
  one case's setup silently drift from the others.
- **A test of a refusal asks for its reason:** the text of the error, or the
  log line (`TestLog`) where only an exit code comes back. An error alone
  also passes when an earlier check refuses.
- `TestShareBlockBuilder` for constructing test shares; well-known
  pubkeys `PUBKEY_G` through `PUBKEY_5G` in test_utils.
- Feature `test-utils` gates shared test infrastructure.

## Do not touch

- Fixture JSON files in `p2poolv2_tests/test_data/`. Override values in test code instead.
- Genesis block definitions in `shares/genesis/`. Genesis shares
  define a share chain starting point.

## Workflow

- For multi-step plans, ask to commit after each step.
- Never create commits yourself. After completing a logical step, ask the user to review and commit before continuing.
- Code reviews stay local -- do not post to GitHub.

## Rust conventions

- **Imports:** All `use` declarations at top of module (or top of
  `#[cfg(test)] mod tests`). Never inside function bodies. Import items
  and refer by short name; at most `parent_module::function`, never
  full crate paths inline.
- **Preallocate collections:** Use `HashMap::with_capacity(n)` /
  `Vec::with_capacity(n)` when the size is known or estimable at
  construction. Flag bare `HashMap::new()` as a potential problem.
- **Error handling:** Do not replace fallible operations with default
  values unless that behaviour is explicitly intended. If error
  handling is unclear, ask.
- Update docstrings for changed functions.

### Hard constraints

- **No `unsafe`.**
- **ASCII only** in all src and comments (no unicode emdashes, arrows, etc.).

### Preferred style

- **No abbreviations or single-character variable names.**
- **Concurrency:** Prefer the actor/channel pattern over locks. If you
  must lock, evaluate deadlock risk and document lock ordering.
- **Functions:** One function does one thing. Extract when a block
  needs a comment to explain it, unless extraction forces lifetimes or
  unnecessary copies.
- Avoid continue/break. Prefer structured control flow because the distributed
  algorithms are easier to reason about without non-local jumps.

## Code comments

- `//` comments are human-owned. **Never rewrite, reflow, or delete
  them.** This is where invariants and hard-won rationale live.
- `//*` star comments are AI-maintained outline statements. Agents may
  add, change, or remove them.
- Extract a well-named function before adding an outline; never
  outline instead of extracting.

Before adding, changing, or reviewing `//*` outlines, read
`.agents/skills/nl-outlines/SKILL.md`.

## Prefer existing code

Before introducing a new utility, helper, or dependency:

- search the workspace for an existing implementation
- reuse existing abstractions
- avoid duplicate helper functions
- add a package only after the steps in `docs/dependency-upgrades.md`

## Performance matters.

- Avoid unnecessary cloning, temporary allocations, and repeated RocksDB lookups.
- When performance and readability conflict, ask before making a large refactor.

## Security

- Never add support for generating private keys. This should be done
  by external third party tools and wallets. Tools that generate
  private keys end up eventually having a security flaw. The only use
  of `rand` crate is for generating session nonces, compact block salt
  and sim jitter.
  
