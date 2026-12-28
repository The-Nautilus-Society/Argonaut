# Corresponding source and building The Argonaut

## License

Future releases made after the GPL transition distribute the combined Argonaut
project code under GPL-3.0-only. Read `LICENSE`, the unchanged
`LICENSE-MIT-legacy` for material previously made available under MIT, and
`THIRD_PARTY_NOTICES.txt`. Previous MIT releases/grants remain valid. Third-party
components, upstream test fixtures, provider trademarks and site artwork retain
their original rights/terms. The checked-in synthetic RAR fixtures are from the
original [unrar.rs repository](https://github.com/muja/unrar.rs) test material.
They are not UnRAR decoder source and are used only by tests. The independent 7-Zip executable is not included in
Argonaut releases or linked into Argonaut; obtain it from its own official source.

## Exact source for a release

The versioned GitHub release includes `Argonaut_<version>_source.tar.gz`,
`Argonaut_<version>_THIRD_PARTY_NOTICES.txt`, GPL license and historical MIT
notice. The source archive includes the exact release commit's project code,
assets used in building, build scripts, workflow recipes, lockfiles and
`RELEASE-SOURCE.txt` (commit and version). Shared Booru cache data is not part
of the code/build and is excluded.

`dependency-sources.json` in that archive lists every exact locked Cargo and
npm package, including source URLs/checksums or integrity values and declared
licenses. For browser runtime npm packages it also identifies original source
revisions/archives when npm distributions contain generated code rather than
their preferred source; TanStack packages provide original TypeScript in
their exact npm package archive. The local vendored Rust package remains in
the project source with its original notices.

The upstream source directions use GPLv3 §6(d)'s provision for equivalent
source copying facilities on another server. Release maintainers must maintain
equivalent no-charge access to all required corresponding source for as long
as needed to satisfy the license, and must not distribute binaries if the
required source cannot be obtained. If an upstream source link ceases working,
restore lawful equivalent source access before continuing distribution. Keep
source and notices available alongside every downloadable release binary;
retaining a commit alone is not a substitute for ensuring dependency source
access. Preserve source directions for older builds even if their binary
assets are retired.

Extract the source bundle and follow these build instructions. The Git commit,
lockfiles, source URLs and integrity values identify exactly the versioned
inputs. This is an online, reproducible source-access route, not a claim that
all build dependencies have been vendored offline. Platform SDKs and general
purpose compiler/build tools are obtained separately from their distributors.

## Build locally

1. Install Node.js 22, Rust stable and Tauri's prerequisites. Windows needs the
   MSVC build tools and WebView2; macOS needs Xcode command-line tools; Linux
   (Ubuntu 22.04+) needs the dependencies listed in
   `.github/workflows/package-platform.yml` (WebKitGTK, GTK, libsoup, librsvg,
   libayatana-appindicator, libxdo and OpenSSL development packages).
2. In the source root, run `npm ci`. For the exact release version, run
   `node scripts/set-version.mjs <version-from-RELEASE-SOURCE.txt>`.
3. Build the application and installers:

   ```sh
   npm run build
   npx tauri build --config '{"bundle":{"createUpdaterArtifacts":false}}'
   ```

4. On macOS, an official dual-architecture build additionally uses
   `rustup target add aarch64-apple-darwin x86_64-apple-darwin` followed by the
   same Tauri build command with `--target universal-apple-darwin`.
5. To run Rust tests: `cargo test --locked --manifest-path src-tauri/Cargo.toml`.
   Full RAR extraction fixtures need the independently installed official
   7-Zip CLI with actual RAR decoders, as documented in the main README.

The official release private signing key is not required to build, install
and run your own modified copy. The signed official update channel remains
separate; own builds can be installed manually. Do not disable official update
verification or use the official publisher's private signing key.

## Maintaining notices and source delivery

On Linux with the locked npm dependencies installed and Cargo available:

```sh
python3 scripts/source-compliance.py notices
# Review the generated notice diff and any missing upstream notice/source-map entries.
python3 scripts/source-compliance.py notices --check
```

The notice generator preserves distinct original license files (including
nested native-source notices) and the versioned supplemental upstream notices.
The source manifest tracks all locked dependencies. Review changes to
licenses, original source references, SDK-derived bindings and bundled assets
when relocking dependencies; SPDX declarations alone are not an ownership or
compatibility certification. The CI source job is a prerequisite for release
publication. To assemble a candidate from a clean committed checkout:

```sh
python3 scripts/source-compliance.py source --version 0.2.123 --output Argonaut_0.2.123_source.tar.gz
```

The project uses independently installed full 7-Zip for RAR extraction. Do not
substitute linked UnRAR code or Homebrew's decoder-limited build. Gallery-dl's
GPL-2.0-only code remains incompatible with copying into this GPL-3.0-only
project; use upstream interface facts only, not its source.
