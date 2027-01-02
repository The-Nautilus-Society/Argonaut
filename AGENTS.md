# The Argonaut contributor notes

When adding a built-in mirror, creator platform, external download host, or Booru, bundle its favicon in the same change. Use the provider's published icon, verify it is actually an image, and make sure it renders with the network blocked. Do not depend on a remote favicon service at app runtime for built-in providers.

See [Provider icons](docs/PROVIDER-ICONS.md) for file locations, keys, and fallbacks.

When adding or changing a mirror site, creator/post route, download host, local shortcut, or Booru URL, keep the Hydrus display URL-class generator up to date. The build regenerates deterministically and writes only changed assets; CI checks that checked-in outputs and supported-source coverage are current. Run `python scripts/generate-hydrus-url-classes.py` and commit the regenerated JSON, PNG, and individual-class ZIP. Cover creator and post routes when defined; mark direct file classes as FILE so Hydrus does not display them by default. Use only synthetic examples, strict path/query matching, no secrets, parsers, or signed URLs. Verify against Hydrus v700 with `--verify-hydrus --check` when its source/dependencies are available.
