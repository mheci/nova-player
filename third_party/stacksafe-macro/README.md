# stacksafe-macro (vendored)

Vendored copy of [stacksafe-macro 0.1.4](https://github.com/fast/stacksafe), Apache-2.0.

Only change: `proc-macro-error2` was replaced with `syn`/`quote` compile errors, which
drops the future-incompat warning E0365 from Nova's dependency graph. Remove this
directory and the `[patch.crates-io]` entry in the root `Cargo.toml` once gpui's
`stacksafe` chain no longer pulls `proc-macro-error2`.
