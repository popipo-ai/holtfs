package holtfspg

import (
	"context"
	"encoding/json"
	"fmt"
	"path"
	"strings"
	"testing"
	"time"
)

type fakeBashBackend struct {
	files          map[string][]byte
	dirs           map[string]struct{}
	stagedFiles    map[string][]byte
	stagedDirs     map[string]struct{}
	snapshot       map[string][]byte
	sessionCounter int
	staged         []StagedOperation
}

func newFakeBashBackend() *fakeBashBackend {
	return &fakeBashBackend{
		files:       make(map[string][]byte),
		dirs:        map[string]struct{}{"/": {}},
		stagedFiles: make(map[string][]byte),
		stagedDirs:  make(map[string]struct{}),
	}
}

func (f *fakeBashBackend) nodeFor(filePath string, kind NodeKind) Node {
	name := baseName(filePath)
	if filePath == "/" {
		name = ""
	}
	modified := "2026-01-01T00:00:00Z"
	node := Node{
		ID:          "id:" + filePath,
		WorkspaceID: "workspace",
		Name:        name,
		Kind:        kind,
		CreatedAt:   modified,
		ModifiedAt:  modified,
	}
	if filePath != "/" {
		parent := parentPath(filePath)
		if parent != "/" {
			node.ParentID = &parent
		}
	}
	if kind == NodeKindFile {
		revision := "rev:" + filePath
		node.CurrentRevisionID = &revision
	}
	return node
}

func (f *fakeBashBackend) Capabilities() Capabilities {
	return Capabilities{
		RevisionChain:         RevisionChainFull,
		Presign:               PresignCapabilities{Get: true, Put: true},
		KernelContractVersion: 1,
		LayoutMode:            "managed",
	}
}

func (f *fakeBashBackend) Stat(_ context.Context, filePath string) (*NodeStat, error) {
	if _, ok := f.dirs[filePath]; ok {
		return &NodeStat{Node: f.nodeFor(filePath, NodeKindDirectory), Path: filePath}, nil
	}
	data, ok := f.files[filePath]
	if !ok {
		return nil, notFoundError(filePath)
	}
	node := f.nodeFor(filePath, NodeKindFile)
	integrity := IntegrityStatusVerified
	ownership := ContentOwnershipManaged
	return &NodeStat{
		Node:              node,
		Path:              filePath,
		SizeBytes:         int64(len(data)),
		MimeType:          "text/plain",
		CurrentRevisionID: node.CurrentRevisionID,
		IntegrityStatus:   &integrity,
		ContentOwnership:  &ownership,
	}, nil
}

func (f *fakeBashBackend) entriesUnder(under string, recursive bool) []NodeEntry {
	entries := make([]NodeEntry, 0)
	for dir := range f.dirs {
		if dir == under || dir == "/" {
			continue
		}
		if recursive || parentPath(dir) == under {
			entries = append(entries, NodeEntry{Node: f.nodeFor(dir, NodeKindDirectory), Path: dir})
		}
	}
	for file := range f.files {
		if recursive || parentPath(file) == under {
			entries = append(entries, NodeEntry{Node: f.nodeFor(file, NodeKindFile), Path: file})
		}
	}
	return entries
}

func (f *fakeBashBackend) List(_ context.Context, filePath string) ([]NodeEntry, error) {
	if _, ok := f.dirs[filePath]; !ok {
		if _, file := f.files[filePath]; file {
			return nil, wrongKindError(filePath + " is not a directory")
		}
		return nil, notFoundError(filePath)
	}
	return f.entriesUnder(filePath, false), nil
}

func (f *fakeBashBackend) Find(_ context.Context, under, glob string) ([]NodeEntry, error) {
	if _, ok := f.dirs[under]; !ok {
		return nil, notFoundError(under)
	}
	entries := f.entriesUnder(under, true)
	filtered := make([]NodeEntry, 0, len(entries))
	for _, entry := range entries {
		matched, err := path.Match(glob, entry.Node.Name)
		if err != nil {
			return nil, invalidInputError("invalid basename glob", "name_glob")
		}
		if matched {
			filtered = append(filtered, entry)
		}
	}
	return filtered, nil
}

func (f *fakeBashBackend) Grep(_ context.Context, pattern, under string, options GrepOptions) ([]GrepHit, error) {
	hits := make([]GrepHit, 0)
	needle := pattern
	if options.IgnoreCase {
		needle = strings.ToLower(pattern)
	}
	for filePath, data := range f.files {
		if under != "/" && !strings.HasPrefix(filePath, under+"/") {
			continue
		}
		for index, line := range splitLines(string(data)) {
			haystack := line
			if options.IgnoreCase {
				haystack = strings.ToLower(line)
			}
			if strings.Contains(haystack, needle) {
				hits = append(hits, GrepHit{
					Node:       f.nodeFor(filePath, NodeKindFile),
					Path:       filePath,
					LineNumber: int64(index + 1),
					Line:       line,
				})
			}
		}
	}
	return hits, nil
}

func (f *fakeBashBackend) Read(_ context.Context, filePath string) (*FileContent, error) {
	if _, ok := f.dirs[filePath]; ok {
		return nil, newError("is_directory", filePath+" is a directory", nil, &filePath, stringPointer("node_kind"), false)
	}
	data, ok := f.files[filePath]
	if !ok {
		return nil, notFoundError(filePath)
	}
	return &FileContent{Data: append([]byte(nil), data...), MimeType: "text/plain", Inline: true}, nil
}

func (f *fakeBashBackend) Write(_ context.Context, filePath string, data []byte, _ WriteOptions) (*Node, error) {
	f.files[filePath] = append([]byte(nil), data...)
	node := f.nodeFor(filePath, NodeKindFile)
	return &node, nil
}

func (f *fakeBashBackend) Edit(ctx context.Context, filePath, oldText, newText string, options WriteOptions) (*Node, error) {
	content, err := f.Read(ctx, filePath)
	if err != nil {
		return nil, err
	}
	matches := countOccurrences(string(content.Data), oldText)
	if matches == 0 {
		return nil, notFoundError(filePath)
	}
	if matches > 1 {
		return nil, newError("conflict", "pattern is not unique", nil, &filePath, stringPointer("edit_pattern"), false)
	}
	updated := strings.Replace(string(content.Data), oldText, newText, 1)
	return f.Write(ctx, filePath, []byte(updated), options)
}

func (f *fakeBashBackend) Mkdir(_ context.Context, filePath string, parents bool, _ WriteOptions) (*Node, error) {
	if _, ok := f.dirs[filePath]; ok {
		if parents {
			node := f.nodeFor(filePath, NodeKindDirectory)
			return &node, nil
		}
		return nil, newError("already_exists", filePath+" already exists", nil, &filePath, stringPointer("sibling_name"), false)
	}
	segments := strings.Split(strings.TrimPrefix(filePath, "/"), "/")
	current := ""
	for index, segment := range segments {
		current += "/" + segment
		if _, ok := f.dirs[current]; ok {
			continue
		}
		isLast := index == len(segments)-1
		if !parents && !isLast {
			if _, ok := f.dirs[parentPath(current)]; !ok {
				return nil, notFoundError(current)
			}
		}
		f.dirs[current] = struct{}{}
	}
	node := f.nodeFor(filePath, NodeKindDirectory)
	return &node, nil
}

func (f *fakeBashBackend) Move(_ context.Context, source, destination string, _ WriteOptions) (*Node, error) {
	if data, ok := f.files[source]; ok {
		f.files[destination] = data
		delete(f.files, source)
		node := f.nodeFor(destination, NodeKindFile)
		return &node, nil
	}
	if _, ok := f.dirs[source]; ok {
		for key := range f.files {
			if strings.HasPrefix(key, source+"/") {
				f.files[destination+strings.TrimPrefix(key, source)] = f.files[key]
				delete(f.files, key)
			}
		}
		for key := range f.dirs {
			if key == source || strings.HasPrefix(key, source+"/") {
				f.dirs[destination+strings.TrimPrefix(key, source)] = struct{}{}
				delete(f.dirs, key)
			}
		}
		node := f.nodeFor(destination, NodeKindDirectory)
		return &node, nil
	}
	return nil, notFoundError(source)
}

func (f *fakeBashBackend) Remove(_ context.Context, filePath string, recursive bool, _ WriteOptions) (int64, error) {
	affected := int64(0)
	if _, ok := f.files[filePath]; ok {
		delete(f.files, filePath)
		return 1, nil
	}
	if _, ok := f.dirs[filePath]; ok {
		for key := range f.files {
			if strings.HasPrefix(key, filePath+"/") {
				delete(f.files, key)
				affected++
			}
		}
		for key := range f.dirs {
			if key == filePath || strings.HasPrefix(key, filePath+"/") {
				delete(f.dirs, key)
			}
		}
		_ = recursive
		return affected, nil
	}
	return 0, notFoundError(filePath)
}

func (f *fakeBashBackend) Restore(_ context.Context, _ string, _ WriteOptions) error { return nil }

func (f *fakeBashBackend) Log(_ context.Context, _ string, _ int64) ([]OpEntry, error) {
	return []OpEntry{{LogID: "log-1", WorkspaceID: "workspace", Op: "write", CreatedAt: "2026-01-01T00:00:00Z"}}, nil
}

func (f *fakeBashBackend) Undo(_ context.Context, _ string, toRevisionID string, _ WriteOptions) (*Revision, error) {
	return &Revision{ID: toRevisionID, Status: "committed"}, nil
}

func (f *fakeBashBackend) Savepoint(_ context.Context) (*Savepoint, error) {
	f.snapshot = make(map[string][]byte, len(f.files))
	for key, data := range f.files {
		f.snapshot[key] = append([]byte(nil), data...)
	}
	return &Savepoint{Workspace: "workspace", Watermark: "watermark", CreatedAt: "2026-01-01T00:00:00Z"}, nil
}

func (f *fakeBashBackend) UndoTo(_ context.Context, _ Savepoint, _ UndoToOptions) (*UndoReport, error) {
	if f.snapshot != nil {
		f.files = make(map[string][]byte, len(f.snapshot))
		for key, data := range f.snapshot {
			f.files[key] = append([]byte(nil), data...)
		}
	}
	return &UndoReport{Reverted: []RevertedOp{}, Conflicts: []UndoConflict{}, Completed: true}, nil
}

func (f *fakeBashBackend) ReadURL(_ context.Context, filePath string, _ int64) (string, error) {
	return "memory://" + filePath, nil
}

func (f *fakeBashBackend) ReadRevisionContent(_ context.Context, revisionID string) ([]byte, error) {
	return []byte(revisionID), nil
}

func (f *fakeBashBackend) Stage(_ context.Context, _ int64, _ string) (*StagingSession, error) {
	f.sessionCounter++
	info := StagingSessionInfo{
		ID:          fmt.Sprintf("session-%d", f.sessionCounter),
		WorkspaceID: "workspace",
		Status:      "open",
		ExpiresAt:   time.Now().Add(time.Hour).UTC().Format(time.RFC3339),
	}
	return &StagingSession{info: info}, nil
}

func (f *fakeBashBackend) stagingWrite(_ context.Context, _ string, filePath string, data []byte, _ WriteOptions) (*StagedOpRecord, error) {
	f.stagedFiles[filePath] = append([]byte(nil), data...)
	f.staged = append(f.staged, StagedOperation{Op: "write", Path: filePath})
	return &StagedOpRecord{OpID: fmt.Sprintf("op-%d", len(f.staged))}, nil
}

func (f *fakeBashBackend) stagingEdit(_ context.Context, _ string, filePath, oldText, newText string, _ WriteOptions) (*StagedOpRecord, error) {
	data, ok := f.stagedFiles[filePath]
	if !ok {
		data, ok = f.files[filePath]
	}
	if !ok {
		return nil, notFoundError(filePath)
	}
	matches := countOccurrences(string(data), oldText)
	if matches == 0 {
		return nil, notFoundError(filePath)
	}
	if matches > 1 {
		return nil, newError("conflict", "pattern is not unique", nil, &filePath, stringPointer("edit_pattern"), false)
	}
	f.stagedFiles[filePath] = []byte(strings.Replace(string(data), oldText, newText, 1))
	f.staged = append(f.staged, StagedOperation{Op: "write", Path: filePath})
	return &StagedOpRecord{OpID: fmt.Sprintf("op-%d", len(f.staged))}, nil
}

func (f *fakeBashBackend) stagingMkdir(_ context.Context, _ string, filePath string, _ bool) (*StagedOpRecord, error) {
	f.stagedDirs[filePath] = struct{}{}
	f.staged = append(f.staged, StagedOperation{Op: "mkdir", Path: filePath})
	return &StagedOpRecord{OpID: fmt.Sprintf("op-%d", len(f.staged))}, nil
}

func (f *fakeBashBackend) stagingMove(ctx context.Context, _ string, source, destination string) (*StagedOpRecord, error) {
	if _, err := f.Move(ctx, source, destination, WriteOptions{}); err != nil {
		return nil, err
	}
	f.staged = append(f.staged, StagedOperation{Op: "move", Source: source, Destination: destination})
	return &StagedOpRecord{OpID: fmt.Sprintf("op-%d", len(f.staged))}, nil
}

func (f *fakeBashBackend) stagingRemove(ctx context.Context, _ string, filePath string, recursive bool) (*StagedOpRecord, error) {
	if _, err := f.Remove(ctx, filePath, recursive, WriteOptions{}); err != nil {
		return nil, err
	}
	f.staged = append(f.staged, StagedOperation{Op: "delete", Path: filePath})
	return &StagedOpRecord{OpID: fmt.Sprintf("op-%d", len(f.staged))}, nil
}

func (f *fakeBashBackend) stagingRestore(_ context.Context, _ string, filePath string) (*StagedOpRecord, error) {
	f.staged = append(f.staged, StagedOperation{Op: "restore", Path: filePath})
	return &StagedOpRecord{OpID: fmt.Sprintf("op-%d", len(f.staged))}, nil
}

func (f *fakeBashBackend) stagingInfo(_ context.Context, sessionID string) (*StagingSessionInfo, error) {
	return &StagingSessionInfo{ID: sessionID, WorkspaceID: "workspace", Status: "open", ExpiresAt: "2026-01-01T00:00:00Z"}, nil
}

func (f *fakeBashBackend) stagingCommit(_ context.Context, sessionID string, _ WriteOptions) (*StagedCommit, error) {
	for key, data := range f.stagedFiles {
		f.files[key] = data
	}
	for key := range f.stagedDirs {
		f.dirs[key] = struct{}{}
	}
	f.stagedFiles = make(map[string][]byte)
	f.stagedDirs = make(map[string]struct{})
	return &StagedCommit{SessionID: sessionID, Operations: []StagedOpResult{}, CommittedAt: "2026-01-01T00:00:00Z"}, nil
}

func (f *fakeBashBackend) stagingAbort(_ context.Context, _ string) error { return nil }

func newTestBash(t *testing.T, mode WriteMode) (*Bash, *fakeBashBackend) {
	t.Helper()
	backend := newFakeBashBackend()
	return newBash(backend, nil, BashOptions{WriteMode: mode}), backend
}

func stderrCode(t *testing.T, result BashResult) string {
	t.Helper()
	var decoded Error
	if err := json.Unmarshal([]byte(result.Stderr), &decoded); err != nil {
		t.Fatalf("stderr is not a JSON error: %q (%v)", result.Stderr, err)
	}
	return decoded.Code
}

func TestBashRejectsUnsupportedSyntax(t *testing.T) {
	t.Parallel()
	bash, _ := newTestBash(t, WriteModeDirect)
	sources := []string{
		"echo $(pwd)",
		"echo `id`",
		"echo $HOME",
		"true &",
		"cat < /a",
		"echo x 2> /a",
		"if true; then echo x; fi",
		"echo {a,b}",
		"(echo x)",
		"echo 'unterminated",
	}
	for _, source := range sources {
		result := bash.Execute(context.Background(), source)
		if result.ExitCode == 0 {
			t.Fatalf("source %q was accepted", source)
		}
		if code := stderrCode(t, result); code != "unsupported_syntax" {
			t.Fatalf("source %q: expected unsupported_syntax, got %s", source, code)
		}
	}
}

func TestBashRejectsUnknownWriteMode(t *testing.T) {
	t.Parallel()
	bash, _ := newTestBash(t, WriteMode("sideways"))
	result := bash.Execute(context.Background(), "ls /")
	if result.ExitCode == 0 {
		t.Fatal("unknown write mode was accepted")
	}
	if code := stderrCode(t, result); code != "invalid_input" {
		t.Fatalf("expected invalid_input, got %s", code)
	}
}

func TestBashReadOnlyBlocksWrites(t *testing.T) {
	t.Parallel()
	bash, backend := newTestBash(t, WriteModeReadOnly)
	if backend == nil {
		t.Fatal("missing backend")
	}
	result := bash.Execute(context.Background(), "echo hello > /a.txt")
	if result.ExitCode == 0 {
		t.Fatal("readonly write was accepted")
	}
	if code := stderrCode(t, result); code != "unsupported" {
		t.Fatalf("expected unsupported, got %s", code)
	}
	result = bash.Execute(context.Background(), "ls -l /")
	if result.ExitCode != 0 {
		t.Fatalf("read command failed in readonly mode: %s", result.Stderr)
	}
}

func TestBashDirectCommands(t *testing.T) {
	t.Parallel()
	bash, backend := newTestBash(t, WriteModeDirect)
	ctx := context.Background()

	if result := bash.Execute(ctx, "mkdir -p -- /notes"); result.ExitCode != 0 {
		t.Fatalf("mkdir: %s", result.Stderr)
	}
	if result := bash.Execute(ctx, "echo hello > /notes/a.txt"); result.ExitCode != 0 {
		t.Fatalf("echo: %s", result.Stderr)
	}
	if got := string(backend.files["/notes/a.txt"]); got != "hello\n" {
		t.Fatalf("unexpected file content %q", got)
	}
	result := bash.Execute(ctx, "cat -- /notes/a.txt")
	if result.ExitCode != 0 || string(result.Stdout) != "hello\n" {
		t.Fatalf("cat: %d %q %s", result.ExitCode, result.Stdout, result.Stderr)
	}
	result = bash.Execute(ctx, "wc -c -- /notes/a.txt")
	if result.ExitCode != 0 || strings.TrimSpace(string(result.Stdout)) != "6" {
		t.Fatalf("wc: %q %s", result.Stdout, result.Stderr)
	}
	if result := bash.Execute(ctx, "echo world >> /notes/a.txt"); result.ExitCode != 0 {
		t.Fatalf("append: %s", result.Stderr)
	}
	if got := string(backend.files["/notes/a.txt"]); got != "hello\nworld\n" {
		t.Fatalf("unexpected appended content %q", got)
	}
	result = bash.Execute(ctx, "head -n 1 -- /notes/a.txt")
	if result.ExitCode != 0 || string(result.Stdout) != "hello\n" {
		t.Fatalf("head: %q %s", result.Stdout, result.Stderr)
	}
	result = bash.Execute(ctx, "tail -n 1 -- /notes/a.txt")
	if result.ExitCode != 0 || string(result.Stdout) != "world\n" {
		t.Fatalf("tail: %q %s", result.Stdout, result.Stderr)
	}
	result = bash.Execute(ctx, "edit -- /notes/a.txt hello hi")
	if result.ExitCode != 0 {
		t.Fatalf("edit: %s", result.Stderr)
	}
	if got := string(backend.files["/notes/a.txt"]); got != "hi\nworld\n" {
		t.Fatalf("unexpected edited content %q", got)
	}
	if result := bash.Execute(ctx, "cp -- /notes/a.txt /notes/b.txt"); result.ExitCode != 0 {
		t.Fatalf("cp: %s", result.Stderr)
	}
	if result := bash.Execute(ctx, "edit -- /notes/b.txt world there"); result.ExitCode != 0 {
		t.Fatalf("edit b: %s", result.Stderr)
	}
	result = bash.Execute(ctx, "diff -- /notes/a.txt /notes/b.txt")
	if result.ExitCode != 0 {
		t.Fatalf("diff: %s", result.Stderr)
	}
	text := string(result.Stdout)
	if !strings.Contains(text, "-world") || !strings.Contains(text, "+there") {
		t.Fatalf("unexpected diff %q", text)
	}
	result = bash.Execute(ctx, "find / -name '*.txt'")
	if result.ExitCode != 0 || !strings.Contains(string(result.Stdout), "/notes/a.txt") {
		t.Fatalf("find: %q %s", result.Stdout, result.Stderr)
	}
	if result := bash.Execute(ctx, "mv -- /notes/b.txt /notes/c.txt"); result.ExitCode != 0 {
		t.Fatalf("mv: %s", result.Stderr)
	}
	if _, ok := backend.files["/notes/c.txt"]; !ok {
		t.Fatal("mv did not move the file")
	}
	if result := bash.Execute(ctx, "rm -- /notes/c.txt"); result.ExitCode != 0 {
		t.Fatalf("rm: %s", result.Stderr)
	}
	if _, ok := backend.files["/notes/c.txt"]; ok {
		t.Fatal("rm did not remove the file")
	}
	result = bash.Execute(ctx, "stat -- /notes/a.txt")
	if result.ExitCode != 0 || !strings.Contains(string(result.Stdout), "type=file") {
		t.Fatalf("stat: %q %s", result.Stdout, result.Stderr)
	}
	result = bash.Execute(ctx, "tree /notes")
	if result.ExitCode != 0 || !strings.Contains(string(result.Stdout), "a.txt") {
		t.Fatalf("tree: %q %s", result.Stdout, result.Stderr)
	}
}

func TestBashConnectors(t *testing.T) {
	t.Parallel()
	bash, _ := newTestBash(t, WriteModeDirect)
	ctx := context.Background()
	result := bash.Execute(ctx, "cat -- /missing.txt || echo fallback")
	if result.ExitCode != 0 || string(result.Stdout) != "fallback\n" {
		t.Fatalf("|| connector: %d %q %s", result.ExitCode, result.Stdout, result.Stderr)
	}
	result = bash.Execute(ctx, "cat -- /missing.txt && echo never")
	if strings.Contains(string(result.Stdout), "never") {
		t.Fatalf("&& ran after a failure: %q", result.Stdout)
	}
	result = bash.Execute(ctx, "echo one; echo two")
	if result.ExitCode != 0 || string(result.Stdout) != "two\n" {
		t.Fatalf("; connector: %q %s", result.Stdout, result.Stderr)
	}
}

func TestBashStagingShadowAndCommit(t *testing.T) {
	t.Parallel()
	bash, backend := newTestBash(t, WriteModeStaging)
	ctx := context.Background()
	if result := bash.Execute(ctx, "mkdir -p -- /reports"); result.ExitCode != 0 {
		t.Fatalf("mkdir: %s", result.Stderr)
	}
	if result := bash.Execute(ctx, "echo '# Daily report' > /reports/daily.md"); result.ExitCode != 0 {
		t.Fatalf("echo: %s", result.Stderr)
	}
	result := bash.Execute(ctx, "cat -- /reports/daily.md")
	if string(result.Stdout) != "# Daily report\n" {
		t.Fatalf("shadow read failed: %q", result.Stdout)
	}
	result = bash.Execute(ctx, "diff -- /reports/daily.md")
	if !strings.Contains(string(result.Stdout), "+# Daily report") {
		t.Fatalf("staging diff did not show the shadow: %q", result.Stdout)
	}
	result = bash.Execute(ctx, "edit -- /reports/daily.md '# Daily report' '# Daily report v2'")
	if result.ExitCode != 0 {
		t.Fatalf("edit: %s", result.Stderr)
	}
	if got := string(backend.stagedFiles["/reports/daily.md"]); got != "# Daily report v2\n" {
		t.Fatalf("unexpected staged content %q", got)
	}
	if _, committed := backend.files["/reports/daily.md"]; committed {
		t.Fatal("staged content must stay invisible before commit")
	}
	if bash.StagingID() == "" {
		t.Fatal("staging session was not opened")
	}
	if _, err := bash.CommitStaging(ctx, WriteOptions{}); err != nil {
		t.Fatalf("commit: %v", err)
	}
	if got := string(backend.files["/reports/daily.md"]); got != "# Daily report v2\n" {
		t.Fatalf("unexpected committed content %q", got)
	}
	if bash.StagingID() != "" {
		t.Fatal("staging session was not cleared after commit")
	}
}

func TestBashSavepointUndoTo(t *testing.T) {
	t.Parallel()
	bash, backend := newTestBash(t, WriteModeDirect)
	ctx := context.Background()
	if result := bash.Execute(ctx, "echo keep > /keep.txt"); result.ExitCode != 0 {
		t.Fatalf("write: %s", result.Stderr)
	}
	result := bash.Execute(ctx, "savepoint")
	if result.ExitCode != 0 {
		t.Fatalf("savepoint: %s", result.Stderr)
	}
	token := strings.TrimSpace(string(result.Stdout))
	if result := bash.Execute(ctx, "echo oops > /mistake.txt"); result.ExitCode != 0 {
		t.Fatalf("write mistake: %s", result.Stderr)
	}
	if _, ok := backend.files["/mistake.txt"]; !ok {
		t.Fatal("mistake file missing before undo")
	}
	result = bash.Execute(ctx, "undo --to '"+token+"'")
	if result.ExitCode != 0 {
		t.Fatalf("undo --to: %s", result.Stderr)
	}
	if _, ok := backend.files["/mistake.txt"]; ok {
		t.Fatal("undo --to did not remove the mistake file")
	}
	if _, ok := backend.files["/keep.txt"]; !ok {
		t.Fatal("undo --to removed the pre-savepoint file")
	}
}

func TestBashRegisterCommandPipeline(t *testing.T) {
	t.Parallel()
	bash, _ := newTestBash(t, WriteModeDirect)
	err := bash.RegisterCommand("orders", "list host orders", func(_ context.Context, _ CommandContext) (CommandResult, error) {
		return CommandOutput("a\tpriority=high\nb\tpriority=low\n"), nil
	})
	if err != nil {
		t.Fatalf("register: %v", err)
	}
	result := bash.Execute(context.Background(), "orders | grep priority=high")
	if result.ExitCode != 0 || string(result.Stdout) != "a\tpriority=high\n" {
		t.Fatalf("pipeline: %d %q %s", result.ExitCode, result.Stdout, result.Stderr)
	}
	if err := bash.RegisterCommand("orders", "duplicate", nil); !isCode(err, "invalid_input") {
		t.Fatalf("duplicate registration accepted: %v", err)
	}
	if err := bash.RegisterCommand("ls", "shadow builtin", nil); !isCode(err, "invalid_input") {
		t.Fatalf("builtin override accepted: %v", err)
	}
	if err := bash.RegisterCommand("1bad", "bad name", nil); !isCode(err, "invalid_input") {
		t.Fatalf("invalid name accepted: %v", err)
	}
}

func TestBashToolSchemaPromptAndTruncation(t *testing.T) {
	t.Parallel()
	bash, _ := newTestBash(t, WriteModeStaging)
	if err := bash.RegisterCommand("orders", "list host orders", func(_ context.Context, _ CommandContext) (CommandResult, error) {
		return CommandOutput(strings.Repeat("x", 100)), nil
	}); err != nil {
		t.Fatalf("register: %v", err)
	}
	tool := NewBashTool(bash, BashToolOptions{MaxOutputChars: 32})
	if tool.Name() != "holtfs_bash" {
		t.Fatalf("unexpected name %q", tool.Name())
	}
	if !strings.Contains(tool.Description(), "orders: list host orders") {
		t.Fatalf("prompt is missing the registered command: %s", tool.Description())
	}
	if !strings.Contains(tool.Description(), "Write mode: staging") {
		t.Fatalf("prompt is missing the write mode: %s", tool.Description())
	}
	schema := tool.InputSchema()
	if schema["type"] != "object" {
		t.Fatalf("unexpected schema %+v", schema)
	}
	encoded, err := tool.InputSchemaJSON()
	if err != nil || !strings.Contains(string(encoded), `"command"`) {
		t.Fatalf("schema JSON: %s %v", encoded, err)
	}
	invalid := tool.Execute(context.Background(), "")
	if invalid.ExitCode != 1 || !strings.Contains(invalid.Stderr, "invalid_input") {
		t.Fatalf("unexpected invalid-input result %+v", invalid)
	}
	result := tool.Execute(context.Background(), "orders")
	if result.ExitCode != 0 {
		t.Fatalf("tool execute: %s", result.Stderr)
	}
	if !result.Truncated || !strings.Contains(result.Stderr, "truncated") {
		t.Fatalf("expected truncation marker, got %+v", result)
	}
	if result.OutputChars > 32 {
		t.Fatalf("output budget exceeded: %d", result.OutputChars)
	}
}
