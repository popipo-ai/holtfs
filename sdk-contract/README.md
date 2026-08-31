# SDK parity contract

`fixture-v1.json` is the versioned behavioral input shared by the Rust, Go, Node.js, and Python
facade runners. A breaking change to its fields or expected behavior requires a new fixture version;
language runners may translate types, but must not replace these values with language-specific
copies.

`command-catalog-v1.json` is the generated canonical Rust L2 discovery contract shared by the
Rust, Go, Node.js, and Python package surfaces. Its `fingerprint` changes with command or grammar
metadata; regenerate it only through `make command-catalog-generate`. Runtime consumers should
call their SDK's built-in catalog function or `help --json`, not read this test fixture directly.
