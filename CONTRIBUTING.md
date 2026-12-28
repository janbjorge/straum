# Contributing

Open an issue before you start a large change. Say what you want to do
and why.

## Set up

Every tool runs through [just](https://just.systems). Run `just` to
list the recipes. `.github/workflows/ci.yml` names the version of each
tool. PostgreSQL tests need Docker with Compose.

Run `just check <crate>` for each crate that you change. CI runs all
of them. [AGENTS.md](AGENTS.md) lists the other recipes, such as
`just docs` for a change in `docs/`.

## Rules

[AGENTS.md](AGENTS.md) holds the rules. It is written for coding
agents, and it applies to people too. These are the main ones:

- Write one change in each commit, with a short imperative subject.
- Change the documents that describe the change in the same commit.
- Write prose in ASD-STE100 Simplified Technical English
  ([ADR-0020](docs/adr/0020-prose-follows-asd-ste100-simplified-technical-english.md)).
- Test each behavior that can give a wrong answer, lose data or refuse a
  user.
- Do not add a dependency that `std` can replace, or one for a small
  helper.

The records in [docs/adr/](docs/adr/) hold the settled decisions. If a
change goes against a record, say so in the issue first.

## License

Your contribution is under the [Apache-2.0](LICENSE-APACHE) license of
the project.

## Security

Do not report a vulnerability in an issue. Follow [SECURITY.md](SECURITY.md).
