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

## Licensing of contributions

Risky is licensed under either of Apache-2.0 or MIT, at your option.
Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

## Releasing a version

The [publish workflow](.github/workflows/publish.yml) publishes the workspace
crates to crates.io whenever a GitHub release is published.

1. Set the workspace version and update the changelog on `main`.
2. Run the workflow manually on `main` to check the packages. Nothing is
   uploaded.
3. Publish a GitHub release whose tag is `v` followed by the workspace
   version, such as `v0.9.0`. The workflow checks the packages again, checks
   that the tag matches the version, and publishes the crates in dependency
   order.

Publishing runs in the `crates-io` GitHub environment, whose
`CRATES_IO_TOKEN` secret must be allowed to publish every workspace package.
Add required reviewers to that environment to approve each upload. crates.io
limits how quickly new crate names can be published, so the first release of
new crates can take a while: the workflow waits out the limit and continues.
If a run fails partway, rerun it: crates already published at that version
are skipped.
