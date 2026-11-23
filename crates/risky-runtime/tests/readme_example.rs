//! The library example in the repository README is the `permissions`
//! example, verbatim, so it is compiled with the other examples.

#[test]
fn readme_quotes_the_permissions_example() {
    let readme = include_str!("../../../README.md");
    let example = include_str!("../examples/permissions.rs");
    let block = readme
        .split("```rust,no_run\n")
        .nth(1)
        .and_then(|rest| rest.split("```").next())
        .expect("README has a rust,no_run block");
    assert_eq!(
        block, example,
        "update README.md to match examples/permissions.rs"
    );
}
