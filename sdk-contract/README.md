# SDK parity contract

`fixture-v1.json` is the versioned behavioral input shared by the Rust, Go, Node.js, and Python
facade runners. A breaking change to its fields or expected behavior requires a new fixture version;
language runners may translate types, but must not replace these values with language-specific
copies.
