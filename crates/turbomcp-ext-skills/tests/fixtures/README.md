# Vendored Skills extension fixtures

`schema.json` and `examples/` come from the authoritative Skills extension
checkout (`modelcontextprotocol/ext-skills`), `schema/beta/schema.json` and the
JSON examples in `specification/beta/skills.mdx`, at commit
`c040fe23ec084fbb540390f994a50c8c75e72f7b`. The three `directory-result*.json`
files are the upstream schema-test fixtures.

The extension versions independently of the core protocol. Re-vendor both
together when updating to a newer extension revision; do not mix schema and
examples from different revisions.
