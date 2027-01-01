# Summary

[Introduction](introduction.md)

# Running a pool

- [Running P2Poolv2 on Bitcoin Cash](bch-quickstart.md)
- [Requirements](requirements.md)
- [Docker, Ansible and Umbrel](deployment.md)
- [Connecting a miner](connecting-a-miner.md)
- [Miner options](miner-options.md)
- [Small miners](small-miners.md)
- [Trading shares for BCH](atomic-swap/bch-share-trading.md)
- [Known attacks and threat model](known-attacks.md)

# How P2Poolv2 works

- [Why P2Poolv2](why-p2poolv2.md)
- [Comparison with SV2 and DATUM](compare-datum-sv2.md)
- [P2P network of miners](p2p-network.md)
  - [Private networking: Tor, I2P, Yggdrasil and Nostr](private-networking.md)
  - [Results: one node on every network](network-results.md)
- [Node components](node-components.md)
- [Stratum server and vardiff](stratum.md)
- [Share chain](sharechain/README.md)
  - [Share commitments](sharechain/share-commitments.md)
  - [Share validation](sharechain/validation.md)
  - [Mining on the current chain](sharechain/current-chain.md)
  - [PPLNS accounting](sharechain/pplns-accounting.md)
  - [Share transactions](sharechain/transactions.md)
  - [Spending share outputs](sharechain/spending-outputs.md)
  - [Share ownership: what was weighed](sharechain/share-ownership.md)
  - [Moving shares by signing a line of text](sharechain/signed-lines.md)
  - [Pool size limits](sharechain/pool-size.md)
  - [Rule history](sharechain/rule-history.md)
  - [Share chain redesign for payout variance and fees](sharechain/small-miners-design.md)
  - [Payouts that survive a deep reorg (design)](sharechain/reorg-safe-payouts-design.md)
- [Payouts](payouts/README.md)
  - [Coinbase payouts](payouts/coinbase.md)
  - [Selling shares](payouts/selling-shares.md)
- [Upstream port map](upstream-port-map.md)

# Porting the share chain

- [Porting to other pool software: start here](porting/README.md)
  - [The BCH P2Pool Stratum V2 extensions are mandatory](porting/bch-sv2-extensions.md)
  - [Adapter: Miningcore](porting/adapters/miningcore.md)
  - [Adapter: CKPool](porting/adapters/ckpool.md)
  - [Adapter: C or C++ pool](porting/adapters/c-cpp.md)

# Native peer specification

- [How to read this, and what to copy](porting/for-agents.md)
- [01 Transport and handshake](porting/spec/01-transport-and-handshake.md)
- [02 Wire messages](porting/spec/02-wire-messages.md)
- [03 Share format](porting/spec/03-share-format.md)
- [04 Difficulty](porting/spec/04-difficulty.md)
- [05 Validation](porting/spec/05-validation.md)
- [06 Coinbase and commitments](porting/spec/06-coinbase-and-commitments.md)
- [07 PPLNS accounting](porting/spec/07-pplns-accounting.md)
- [08 Sync and relay](porting/spec/08-sync-and-relay.md)
- [09 Limits and anti-spam](porting/spec/09-limits-and-anti-spam.md)
- [Conformance checklist](porting/conformance.md)
- [Test vectors](porting/vectors/README.md)

# Bitcoin Cash design

- [Plan and decisions](bch-plan.md)
- [Design checks](bch-design.md)
- [Job Declaration](bch-job-declaration.md)
- [Auxiliary work proofs](bch-auxpow.md)
- [Bitcoin assumptions audit](bch-btc-assumptions-audit.md)
- [Lessons from P2Pool v1 on BCH](p2pool-v1-bch-lessons.md)
- [Out-of-band submission of non-standard transactions](out-of-band/README.md)
  - [Design](out-of-band/design.md)
  - [Lab results](out-of-band/lab.md)
  - [Build plan](out-of-band/build-plan.md)

# Architecture

- [Overview](architecture/README.md)
  - [Share processing pipeline](architecture/share-processing-pipeline.md)
  - [Async flow and concurrency](architecture/async-flow.md)
  - [Store schema](architecture/store-schema.md)
  - [Store architecture](architecture/store-architecture.md)
  - [Pruning](architecture/pruning.md)
  - [Payout distribution](architecture/payout-distribution.md)
  - [Hybrid payouts on Bitcoin Cash](architecture/bch-hybrid-payouts.md)
  - [Proposal: a decentralized PHOTON GPU pool](architecture/photon-pool.md)
  - [P2Pool payouts for standard SV2 Job Declaration clients](architecture/sv2-payout-extension.md)
  - [SV2 large templates extension](architecture/sv2-large-templates-extension.md)
  - [Metrics](architecture/metrics.md)
  - [Share chain address format](architecture/address-format.md)
  - [Mine on the current chain](architecture/mine-on-bitcoin-chain.md)
- [Share difficulty: ASERT](difficulty_adjustment/asert.md)
- [Share difficulty analysis for Bitcoin Cash](difficulty_adjustment/bch-daa-analysis.md)
- [Merge-mined token difficulty analysis (SAFA)](difficulty_adjustment/safa-daa-analysis.md)
- [Difficulty adjustment in CKPool](difficulty_adjustment/ckpool.md)
- [Simulation overview](simulation/overview.md)
- [Simulation runbook](simulation/RUNBOOK.md)
- [Network simulation: what limits P2Pool on BCH](simulation/network-sim.md)
- [Dependencies](dependency-upgrades.md)

# Upstream background (Bitcoin)

- [HTLC scripts](atomic-swap/htlc_scripts.md)
- [Shares for Lightning bitcoin](atomic-swap/p2pool-2-lightinig-example.md)
