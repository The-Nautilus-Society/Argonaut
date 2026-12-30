# Argonaut branding and legacy compatibility

The visible application is The Argonaut. Windows binaries now link the
current display name into both VERSIONINFO ProductName and FileDescription
before installer packaging and signing. The packaging workflow verifies
those fields on the compiled executable and on both portable artifacts.

Some old strings are deliberate interoperability identifiers, not UI names:

- The bundle product name, application identifier, non-Windows package/bin
  names, older package icon names and installer registrations retain the old
  identity until their installed upgrade/uninstall migrations are verified.
  Windows' current executable is named TheArgonaut.exe. A pre-existing
  taskbar pin may have a cached old label and may need repinning; existing
  shortcuts and registry identities must not be rewritten indiscriminately.
- Existing portable/database names remain part of Windows migration and
  remain active on macOS/Linux until those migrations are tested. Existing
  download roots are never renamed by branding changes.
- Old deep-link schemes, portable updater asset aliases, the quiet-restart
  marker, backup member names and historical filenames remain readable.
  They support upgrades and downgrades without making fresh profiles.
- Shared-cache/account export format identifiers and the existing Hydrus
  hash-mismatch namespace are data contracts. Existing Hydrus page names
  and access keys are retained; newly configured defaults and access requests
  use the current brand. The historic cache feed is also checked before
  removing locally exported archives.
- Former branding in the About dialog, README, historical release notes,
  original artwork and legacy integration tests is intentional.
- Old environment-variable names and the optimization reminder key remain
  accepted so existing development workflows and saved preferences continue
  to work.

Do not perform a blanket global rename. Changes to these identifiers require
specific upgrade, downgrade, restore or interoperability tests.
