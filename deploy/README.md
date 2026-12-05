# The trestle deploy action

`open-lakehouse/trestle/deploy` deploys the release a deploy repository's
`deploy.toml` pins to a Neon branch, with `trestle deploy`. `trestle init`
writes such a repository.

It installs Node and Bun and the repository's packages (the Neon CLI and
`@neon/config`). It installs trestle from its release tarball, checked against
the release's sha256, and then runs `trestle deploy <branch>`. That creates the
branch when missing, runs the release's own steps (its migrations and grants),
applies `neon.ts`, configures Neon Auth and checks every function's health.

```yaml
jobs:
  deploy:
    runs-on: ubuntu-latest
    permissions:
      contents: read
    env:
      NEON_API_KEY: ${{ secrets.NEON_API_KEY }}
      NEON_PROJECT_ID: ${{ vars.NEON_PROJECT_ID }}
    steps:
      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1
        with:
          persist-credentials: false
      - uses: open-lakehouse/trestle/deploy@<commit> # olai-trestle-v<version>
        with:
          trestle-version: <version>
```

| Input | |
|---|---|
| `branch` | The Neon branch, created when missing (`@default`: the project's default branch, whatever Neon named it) |
| `trestle-version` | The trestle release to install; required unless `trestle-assets` is given |
| `trestle-assets` | A directory with `trestle-<target>.tar.gz` and its `.sha256`, instead of a download |
| `release` | Deploy this release instead of deploy.toml's pin |
| `assets` | Read the release's assets from this directory |
| `parent` | The parent of a missing branch, over its rule's |
| `allow-protected` | `--allow-protected` on the project's default branch (`false`) |
| `project-id` | The Neon project, over deploy.toml's and `NEON_PROJECT_ID` |
| `working-directory` | The deploy repository (`.`) |
| `install` | Install the repository's packages first (`true`) |
| `token` | The token trestle's release is downloaded with (`github.token`) |

The job sets `NEON_API_KEY`, and `NEON_PROJECT_ID` unless `deploy.toml` or
`project-id` names the project. Function secrets stay on Neon: `trestle secrets
check <branch>` lists the missing ones.

`test/` holds what CI uses to test the action against a trestle built from the
pull request: a stub `neon` and a fixture release.
