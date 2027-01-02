# Argonaut branding and legacy compatibility

The visible application is The Argonaut. Windows binaries link that display
name into both VERSIONINFO ProductName and FileDescription before installer
packaging and signing. The packaging workflow verifies those fields on the
compiled executable and on both portable artifacts.

The Cargo package, Tauri product name, bundle identifier, database filename
and portable data folder now use Argonaut names. First start moves an
existing library from the previous names. A collision between old and new
library paths stops startup and leaves both copies untouched. OS identifier
folders that only contain a WebView cache or thumbnails are not treated as
libraries, and portable mode does not block on those folders.

Some old strings remain as interoperability identifiers, not UI names:

- The `stashddl://` deep-link scheme stays registered so existing download
  shortcuts and Hydrus links still open. New links use `argonaut://`.
- Portable updater asset aliases named `StashDDL_*_x64-portable.exe` remain
  on Stable releases so older portable clients can still find an update.
  A running `stashddl.exe` is renamed to `TheArgonaut.exe` during that update
  when the branded name is free.
- Backup archives written by older builds keep the member name `stashddl.db`
  and the `stashddl-v…` filename prefix. New backups use `argonaut.db` and
  `argonaut-v…`. Restore accepts both.
- Shared-cache and linked-account export format identifiers
  (`stashddl-booru-cache`, `stashddl-linked-accounts`) and the Hydrus
  hash-mismatch namespace `stashddl` are data contracts. Existing Hydrus
  page names and access keys are retained; newly configured defaults use
  the current brand.
- Old environment-variable names remain accepted so existing development
  workflows continue to work.
- The About dialog and README still mention the former name so people
  searching for StashDDL can find the renamed app.
- Historical release notes keep the names that were current when they were
  written.

Do not perform a blanket global rename of the remaining compatibility
strings. Changes to these identifiers require upgrade, downgrade, restore
or interoperability tests.
