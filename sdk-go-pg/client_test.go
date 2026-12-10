package holtfspg

import (
	"context"
	"encoding/json"
	"os"
	"reflect"
	"strings"
	"sync"
	"testing"
)

type fakeExecutor struct {
	hostTx  bool
	respond func(sql string, args []any) (any, error)

	mu      sync.Mutex
	queries []string
	execs   []string
}

func (f *fakeExecutor) QueryValue(_ context.Context, sql string, args ...any) (any, error) {
	f.mu.Lock()
	f.queries = append(f.queries, sql)
	f.mu.Unlock()
	if f.respond == nil {
		return nil, nil
	}
	return f.respond(sql, args)
}

func (f *fakeExecutor) Exec(_ context.Context, sql string, _ ...any) error {
	f.mu.Lock()
	f.execs = append(f.execs, sql)
	f.mu.Unlock()
	return nil
}

func (f *fakeExecutor) HostTransaction() bool { return f.hostTx }

func capabilitiesResponder(contractVersion any) func(string, []any) (any, error) {
	return func(_ string, _ []any) (any, error) {
		return map[string]any{
			"layout_mode":             "managed",
			"revision_chain":          "full",
			"kernel_version":          "0.2.0-test",
			"kernel_contract_version": contractVersion,
			"layout_contract_version": 1,
			"layout_fingerprint":      "fingerprint",
			"schema_version":          8,
		}, nil
	}
}

type fixtureContract struct {
	WorkspaceID      string   `json:"workspace_id"`
	Actor            string   `json:"actor"`
	Directory        string   `json:"directory"`
	File             string   `json:"file"`
	EmptyFile        string   `json:"empty_file"`
	InvalidPaths     []string `json:"invalid_paths"`
	InvalidPathCode  string   `json:"invalid_path_code"`
	InvalidInputCode string   `json:"invalid_input_code"`
	BorrowedKey      string   `json:"borrowed_key"`
	ReservedAdoptKey string   `json:"reserved_adopt_key"`
	OrphanKey        string   `json:"orphan_key"`
	ShellSource      string   `json:"shell_source"`
}

func loadFixture(t *testing.T) fixtureContract {
	t.Helper()
	raw, err := os.ReadFile("../sdk-contract/fixture-v1.json")
	if err != nil {
		t.Fatalf("read fixture: %v", err)
	}
	var fixture fixtureContract
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatalf("decode fixture: %v", err)
	}
	return fixture
}

func TestFixtureInvalidPathsAreRejected(t *testing.T) {
	t.Parallel()
	fixture := loadFixture(t)
	for _, path := range fixture.InvalidPaths {
		if _, err := ValidateWorkspacePath(path); !isCode(err, fixture.InvalidPathCode) {
			t.Fatalf("path %q: expected %s, got %v", path, fixture.InvalidPathCode, err)
		}
	}
	for _, valid := range []string{"/", fixture.Directory, fixture.File, fixture.EmptyFile} {
		if _, err := ValidateWorkspacePath(valid); err != nil {
			t.Fatalf("valid path %q rejected: %v", valid, err)
		}
	}
}

func TestValidateActorSchemaUUIDGlobGrep(t *testing.T) {
	t.Parallel()
	fixture := loadFixture(t)
	if _, err := ValidateActor(fixture.Actor); err != nil {
		t.Fatalf("fixture actor rejected: %v", err)
	}
	if _, err := ValidateActor(""); !isCode(err, "invalid_input") {
		t.Fatalf("empty actor accepted: %v", err)
	}
	if _, err := ValidateActor("agent:\n"); !isCode(err, "invalid_input") {
		t.Fatalf("control actor accepted: %v", err)
	}
	if _, err := ValidateSchemaName("holtfs;drop"); !isCode(err, "invalid_input") {
		t.Fatalf("invalid schema accepted: %v", err)
	}
	if quoted, err := QuotePgIdent("holtfs"); err != nil || quoted != `"holtfs"` {
		t.Fatalf("quote: %q %v", quoted, err)
	}
	if _, err := ValidateUUID(fixture.WorkspaceID, "workspace_id"); err != nil {
		t.Fatalf("fixture workspace rejected: %v", err)
	}
	if _, err := ValidateUUID("not-a-uuid", "workspace_id"); !isCode(err, "invalid_input") {
		t.Fatalf("invalid UUID accepted: %v", err)
	}
	if _, err := ValidateNameGlob("a/b"); !isCode(err, "invalid_input") {
		t.Fatalf("glob with slash accepted: %v", err)
	}
	if _, err := ValidateGrepPattern(""); !isCode(err, "invalid_input") {
		t.Fatalf("empty grep accepted: %v", err)
	}
	if _, err := ValidateAdoptedObjectKey(fixture.ReservedAdoptKey); !isCode(err, "invalid_input") {
		t.Fatalf("reserved adopt key accepted: %v", err)
	}
	if _, err := ValidateAdoptedObjectKey(fixture.BorrowedKey); err != nil {
		t.Fatalf("borrowed key rejected: %v", err)
	}
	if _, err := ValidateObjectKey("/leading", "object_key"); !isCode(err, "invalid_path") {
		t.Fatalf("leading slash accepted: %v", err)
	}
}

func TestOpenHandshakeIsReadOnly(t *testing.T) {
	t.Parallel()
	executor := &fakeExecutor{respond: capabilitiesResponder(float64(1))}
	client, err := Open(context.Background(), Config{
		Executor:    executor,
		WorkspaceID: loadFixture(t).WorkspaceID,
		Actor:       "agent:sdk-go/parity",
	})
	if err != nil {
		t.Fatalf("open: %v", err)
	}
	capabilities := client.Capabilities()
	if capabilities.KernelContractVersion != 1 {
		t.Fatalf("unexpected contract version %d", capabilities.KernelContractVersion)
	}
	if capabilities.RevisionChain != RevisionChainFull {
		t.Fatalf("unexpected chain %s", capabilities.RevisionChain)
	}
	if capabilities.LayoutMode != "managed" {
		t.Fatalf("unexpected layout %s", capabilities.LayoutMode)
	}
	if capabilities.SchemaVersion != 8 {
		t.Fatalf("unexpected schema version %d", capabilities.SchemaVersion)
	}
	if len(executor.queries) != 1 {
		t.Fatalf("expected exactly one handshake query, got %d", len(executor.queries))
	}
	statement := strings.ToUpper(strings.TrimSpace(executor.queries[0]))
	if !strings.HasPrefix(statement, "SELECT") {
		t.Fatalf("open must only issue SELECT, got %q", executor.queries[0])
	}
	for _, ddl := range []string{"CREATE", "ALTER", "DROP", "TRUNCATE"} {
		if strings.Contains(statement, ddl) {
			t.Fatalf("open executed DDL %q: %q", ddl, statement)
		}
	}
}

func TestOpenRejectsUnknownContract(t *testing.T) {
	t.Parallel()
	executor := &fakeExecutor{respond: capabilitiesResponder(float64(2))}
	_, err := Open(context.Background(), Config{
		Executor:    executor,
		WorkspaceID: loadFixture(t).WorkspaceID,
		Actor:       "agent:sdk-go/parity",
	})
	if !isCode(err, "schema_version_too_old") {
		t.Fatalf("expected schema_version_too_old, got %v", err)
	}
}

func TestOpenMapsMissingKernel(t *testing.T) {
	t.Parallel()
	executor := &fakeExecutor{respond: func(string, []any) (any, error) {
		return nil, structuralPgError{state: "42883"}
	}}
	_, err := Open(context.Background(), Config{
		Executor:    executor,
		WorkspaceID: loadFixture(t).WorkspaceID,
		Actor:       "agent:sdk-go/parity",
	})
	if !isCode(err, "schema_missing") {
		t.Fatalf("expected schema_missing, got %v", err)
	}
}

func TestOpenValidatesInputs(t *testing.T) {
	t.Parallel()
	if _, err := Open(context.Background(), Config{Actor: "a"}); !isCode(err, "invalid_input") {
		t.Fatalf("missing executor accepted: %v", err)
	}
	executor := &fakeExecutor{respond: capabilitiesResponder(float64(1))}
	if _, err := Open(context.Background(), Config{Executor: executor, WorkspaceID: "bad", Actor: "a"}); !isCode(err, "invalid_input") {
		t.Fatalf("bad workspace accepted: %v", err)
	}
	if _, err := Open(context.Background(), Config{Executor: executor, WorkspaceID: loadFixture(t).WorkspaceID, Actor: ""}); !isCode(err, "invalid_input") {
		t.Fatalf("empty actor accepted: %v", err)
	}
}

func TestRunInSavepointHostTransaction(t *testing.T) {
	t.Parallel()
	executor := &fakeExecutor{hostTx: true}
	counter := &SavepointCounter{}
	_, err := runInSavepoint(context.Background(), executor, counter, func() (int, error) {
		return 0, errorsNew("kernel failed")
	})
	if err == nil {
		t.Fatal("expected the operation error")
	}
	want := []string{
		"SAVEPOINT holtfs_op_1",
		"ROLLBACK TO SAVEPOINT holtfs_op_1",
		"RELEASE SAVEPOINT holtfs_op_1",
	}
	if !reflect.DeepEqual(executor.execs, want) {
		t.Fatalf("unexpected savepoint protocol: %v", executor.execs)
	}
	executor.execs = nil
	value, err := runInSavepoint(context.Background(), executor, counter, func() (int, error) {
		return 42, nil
	})
	if err != nil || value != 42 {
		t.Fatalf("success path: %d %v", value, err)
	}
	want = []string{"SAVEPOINT holtfs_op_2", "RELEASE SAVEPOINT holtfs_op_2"}
	if !reflect.DeepEqual(executor.execs, want) {
		t.Fatalf("unexpected savepoint release: %v", executor.execs)
	}
}

func TestRunInSavepointAutocommitIssuesNoRoundTrip(t *testing.T) {
	t.Parallel()
	executor := &fakeExecutor{hostTx: false}
	counter := &SavepointCounter{}
	value, err := runInSavepoint(context.Background(), executor, counter, func() (string, error) {
		return "ok", nil
	})
	if err != nil || value != "ok" {
		t.Fatalf("unexpected result: %q %v", value, err)
	}
	if len(executor.execs) != 0 {
		t.Fatalf("autocommit must not issue savepoints: %v", executor.execs)
	}
}

func TestSavepointCounterIsConcurrent(t *testing.T) {
	t.Parallel()
	counter := &SavepointCounter{}
	const workers = 32
	const perWorker = 100
	var wait sync.WaitGroup
	results := make(chan uint64, workers*perWorker)
	for worker := 0; worker < workers; worker++ {
		wait.Add(1)
		go func() {
			defer wait.Done()
			for index := 0; index < perWorker; index++ {
				results <- counter.Next()
			}
		}()
	}
	wait.Wait()
	close(results)
	seen := make(map[uint64]struct{}, workers*perWorker)
	for value := range results {
		if _, duplicate := seen[value]; duplicate {
			t.Fatalf("duplicate savepoint sequence %d", value)
		}
		seen[value] = struct{}{}
	}
	if len(seen) != workers*perWorker {
		t.Fatalf("expected %d unique sequences, got %d", workers*perWorker, len(seen))
	}
}

func TestValidateWorkspacePathSegmentLimit(t *testing.T) {
	t.Parallel()
	long := "/" + strings.Repeat("a", MaxSegmentBytes)
	if _, err := ValidateWorkspacePath(long); err != nil {
		t.Fatalf("255-byte segment rejected: %v", err)
	}
	tooLong := "/" + strings.Repeat("a", MaxSegmentBytes+1)
	if _, err := ValidateWorkspacePath(tooLong); !isCode(err, "invalid_path") {
		t.Fatalf("256-byte segment accepted: %v", err)
	}
}

// errorsNew keeps the savepoint test readable without importing fmt.
func errorsNew(message string) error { return &testError{message: message} }

type testError struct{ message string }

func (e *testError) Error() string { return e.message }
