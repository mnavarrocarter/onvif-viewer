# Repository guidelines

## Commits and pull requests

- Write every commit message and pull request title as a Conventional Commit header: `<type>[(scope)][!]: <description>`, for example `feat: add camera discovery` or `fix(onvif): handle stream disconnects`.
- Use one of these types: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`, `style`, `revert`.
- Keep the description short: the whole header must be 72 characters or fewer. Use the imperative mood ("add", not "added"), with no trailing period. Put details in the commit body, not the header.
- Mark breaking changes with `!` after the type or scope, and explain them in a `BREAKING CHANGE:` footer.
- A "PR Checks" workflow rejects pull requests whose title or commit headers break these rules. Pull requests are squash-merged, so the title becomes the commit on `main`.
- Releases are automated with release-please from the commits on `main`. `feat` bumps the minor version, `fix` and `perf` bump the patch version, and before 1.0 a breaking change bumps the minor version. `feat`, `fix`, `perf` and `revert` commits appear in the changelog. Choose the type for its effect on the release, not only for the files it touches.

## Crate separation

- Split crates around real responsibilities, dependency boundaries, and measured compilation benefits; avoid speculative or empty crates and needless fragmentation.
- Keep protocol and device logic independent of GTK, media rendering, and HTTP server dependencies. Dependencies must flow toward shared services, not from them into frontends.
- Keep dependencies and enabled features as narrow as practical so individual crates can be checked and tested without building unrelated subsystems.
- Place shared types with the behavior that owns them; introduce a separate shared crate only when a real dependency boundary requires it.
- Measure build performance before optimizing crate boundaries.
