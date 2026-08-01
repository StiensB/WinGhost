# Third-party notices

WinGhost uses Rust dependencies recorded in `Cargo.lock`. Their package names,
versions, sources, and declared licenses are the authoritative dependency
attribution baseline for a source or binary release.

This file intentionally does not copy or invent third-party license text.
Before each public release, generate and review a complete attribution report
from the locked dependency graph. A maintainable `cargo-about` procedure is:

```powershell
cargo install cargo-about --locked
cargo about init
cargo about generate about.hbs > THIRD_PARTY_LICENSES.html
```

Run the procedure in a clean working tree, review the generated configuration
and report, then retain the reviewed report with the release. Re-run it whenever
`Cargo.lock` changes. If the project adopts a committed `cargo-about`
configuration or report template, use that reviewed configuration instead of
recreating it.
