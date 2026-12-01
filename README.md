# custom-program

The on-chain programs behind [Pepper](https://pepper.fan) token launches: tokens of YouTube creators and
their videos, traded on a bonding curve in USDC until they graduate to a Raydium CPMM pool, with holder
dividends paid in USDC.

| Program | Program ID | What it does |
|---|---|---|
| [`pepper_curve`](programs/pepper_curve) | `CDPwGWGWbAE8FL5f2oVdzfkTutrnsKJcAcgqWktC3dwZ` | The bonding curve: launch, buy and sell exact-in, every fee taken inside the trade, creator vesting, graduation to a Raydium CPMM pool with its LP locked. A market a fan opened goes to its creator by the creator's own claim, co-signed by the platform, which the multisig can undo while nothing has vested. Since N+3 it also holds the video revenue raise (`programs/pepper_curve/src/raise/`): a raise in USDC, then the monthly revenue its holders receive, with a guarantee and an exit pool. Since N+4 the multisig can move a paused video curve into a raise (`migrate_curve_to_raise`), each holder then claiming its units from a list whose root the multisig signs (`claim_migrated_position`). Since N+6 a migrated raise keeps selling its quotas at USD 1 until its bonding objective or its token's end (`buy_open_quotas`), every quota sellable to the exit pool from the start, and pays its creator that money by the month: each monthly settlement releases one instalment, for the part of the month the creator paid |
| [`pepper_dividends`](programs/pepper_dividends) | `GdWxRsHF5wneNgLQmdoKS9Zcu6enMVzoVTe9EFaxJxcU` | Monthly holder dividends in USDC: each month's USDC sits in its own vault against a Merkle root, and each holder claims their own amount |
| [`pepper_curve_math`](programs/pepper_curve_math) | (a library) | The curve's integer math, shared by the program and the Jupiter SDK, with test vectors |

Framework: Anchor `0.31.1`. IDLs: [`pepper_curve.json`](lib/solana/pepper-curve/idl/pepper_curve.json),
[`pepper_dividends.json`](lib/solana/pepper-dividends/idl/pepper_dividends.json), at the paths the Jupiter SDK
reads them from; both are also published on chain.

Some identifiers keep the platform's earlier name, Fanex (`config.fanex_fee_wallet`, `FanexError`): they
are part of the deployed account layout and of the IDL every client decodes with.

## What runs on mainnet

| Program | Build | Executable hash (`solana-verify`) |
|---|---|---|
| `pepper_curve` | N+6 since 2026-12-01: the verifiable build of this repository's `programs/pepper_curve` | `bee5db15010c02f509ff7c479c9b89a6d3d07c605983cc6fa1285fe7e526472d` |
| `pepper_dividends` | the reserve since 2026-11-19: the verifiable build of `programs/pepper_dividends` | `a3566a9eddf5a632ef6f14c2ffbcbeadc716f9c6c7d60667b3ad1e93d154a6a8` |

Both programs are upgradeable, and their upgrade authority is the vault of a
[Squads v4](https://squads.xyz) multisig, three signatures of five: no single key can change either
program. Read it from the chain:

```bash
solana program show CDPwGWGWbAE8FL5f2oVdzfkTutrnsKJcAcgqWktC3dwZ
solana program show GdWxRsHF5wneNgLQmdoKS9Zcu6enMVzoVTe9EFaxJxcU
```

`main` can be ahead of the binary deployed on a cluster; the table above names what mainnet runs.

## Verify a deployed program

```bash
solana-verify get-program-hash CDPwGWGWbAE8FL5f2oVdzfkTutrnsKJcAcgqWktC3dwZ --url https://api.mainnet-beta.solana.com
solana-verify build --library-name pepper_curve        # in a clone of this repository, Docker running
solana-verify get-executable-hash target/deploy/pepper_curve.so
```

The two hashes are equal when the clone is the source of the deployed binary; the same holds for
`pepper_dividends` with `--library-name pepper_dividends`.

## Repository layout

- `programs/`: the two programs and the math crate.
- `lib/solana/*/idl/`: the IDLs, equal to a fresh `anchor idl build`.
- `lib/solana/__fixtures__/distributor-owners/`: real devnet accounts (public chain data) that
  `pepper_dividends`' host tests decode.
- `tests-onchain/pepper-curve`, `tests-onchain/pepper-dividends`: LiteSVM tests against the built `.so`
  files. Third-party programs the tests load (Raydium, Meteora, Orca, Jupiter, Metaplex, p-token) are not
  committed: dump them from mainnet with `scripts/solana/dump-litesvm-fixtures.sh` (read only, a mainnet RPC
  in `SOLANA_RPC`); the tests pin each file's sha256.
- `tests-onchain/pepper-raise`: LiteSVM tests of the revenue raise, which lives inside `pepper_curve` since its
  upgrade N+3, against the built `pepper_curve.so`.
- `tests-onchain/metadao-launchpad`: Pepper's own messages (a commit, a claim, a refund, each with the amounts
  Pepper's math expects) on MetaDAO's launchpad v0.7 as mainnet runs it, from `fixtures/scenarios.json`. Its
  binary is not committed either: `scripts/solana/dump-launchpad-fixture.sh` dumps it from mainnet, and the
  suite pins its sha256 (`fixtures/SHA256SUMS`).
- `tests-onchain/migration-route-probe`: a test-only program, never deployed, that the pepper-curve suite's
  `migration_route.rs` loads to stand the migration's Jupiter route one invoke level deeper, as a caller above
  `pepper_curve` would.
- `tests-onchain/pepper-curve-jupiter`: the Jupiter SDK, an implementation of Jupiter's `Amm` trait that
  quotes a curve from its account and the config alone, with no network call, and builds the exact-in
  swap; its parity tests run the program's own swap in LiteSVM and compare the tokens received.

## Build and test

The SBF builds take Agave 3.1.14's tools first on `PATH`, as this repository's CI does: Anchor 0.31.1 pins
Solana 2.1.0, and the compute units `migration_route.rs` pins are the probe's 3.1.14 build.

```bash
export PATH="$HOME/.local/share/solana/install/releases/3.1.14/solana-release/bin:$PATH"   # agave-install init 3.1.14
cargo test -p pepper_curve -p pepper_curve_math -p pepper_dividends --lib --locked
cargo-build-sbf --manifest-path programs/pepper_curve/Cargo.toml
cargo-build-sbf --manifest-path programs/pepper_dividends/Cargo.toml
cargo-build-sbf --manifest-path tests-onchain/migration-route-probe/Cargo.toml -- --locked
SOLANA_RPC=<a mainnet RPC> bash scripts/solana/dump-litesvm-fixtures.sh
(cd tests-onchain/pepper-curve && cargo test --locked)
(cd tests-onchain/pepper-dividends && cargo test --locked)
(cd tests-onchain/pepper-raise && cargo test --locked)
SOLANA_RPC=<a mainnet RPC> bash scripts/solana/dump-launchpad-fixture.sh
(cd tests-onchain/metadao-launchpad && cargo test --locked)
cp target/deploy/pepper_curve.so tests-onchain/pepper-curve-jupiter/tests/fixtures/pepper.so
(cd tests-onchain/pepper-curve-jupiter && cargo test --locked)
```

## Security

Please report a vulnerability privately, through this repository's
[security advisories](https://github.com/Pepperoni-team/custom-program/security/advisories/new), never in a
public issue. Both programs publish this policy in their on-chain security metadata.
