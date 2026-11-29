# Contributing to Risky

Start a design PR before implementing a change. Put the initial proposal in
`design/design-proposal-name.md`, replacing `design-proposal-name` with a
short descriptive name. Explain the problem, proposed behavior, affected
interfaces, and how you plan to validate the change. Include assumptions about
guest code or host behavior when they affect the design.

Keep the proposal under 300 lines, including blank lines. CI rejects initial
proposals of 300 lines or more. Wait for maintainers to approve the design
before starting implementation.

Keep implementation commits focused and include the tests or measurements
needed to review each change. See the [development commands](README.md#development)
and [assurance plan](SECURITY.md).

## Releasing a version

Maintainers dispatch the [publish workflow](.github/workflows/publish.yml).
Run its preflight before tagging. When ready to upload, dispatch it on
the matching version tag, such as `v0.9.0`, with publishing enabled.
The `crates-io` GitHub environment supplies a `CRATES_IO_TOKEN` secret
with permission to publish the workspace packages.
