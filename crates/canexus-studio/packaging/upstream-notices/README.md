# Upstream notices for the desktop preview

The notice files are verbatim from the upstream revisions recorded in each
registry release's `.cargo_vcs_info.json`. The packager adds them for the exact
crate versions listed in `UPSTREAM_NOTICE_DIRS` and requires no additional
network access for these files.

| Directory | Upstream revision |
| --- | --- |
| `accesskit` | [AccessKit/accesskit at f302622](https://github.com/AccessKit/accesskit/tree/f3026222559c7f5f46d8f25cb7404de68eb149f0) |
| `clipboard-win` | [DoumanAsh/clipboard-win at ed27008](https://github.com/DoumanAsh/clipboard-win/tree/ed27008ae5d1f10cfbb266de039f0fb35fd05a56) |
| `gl_generator` | [brendanzab/gl-rs at ea503e8](https://github.com/brendanzab/gl-rs/tree/ea503e8d5fb6d73c6030e6191ce738cd3bf3433e) |
| `khronos_api` | [brendanzab/gl-rs at f150967](https://github.com/brendanzab/gl-rs/tree/f150967b1c44ae888e6676f93f639ebc82771bdc) |
| `profiling` | [aclysma/profiling at 8271551](https://github.com/aclysma/profiling/tree/8271551172eb6fa4cba47369aedd93790c623df9) |

The inventory comes from target-filtered Cargo metadata and can include packages
outside the active build graph. The remaining DEV-024 distribution review covers
native libraries, embedded assets, generated code, and both final installers.
