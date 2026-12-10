package holtfspg

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
	_ "github.com/jackc/pgx/v5/stdlib"
)

// TestMain tears down the shared PostgreSQL 17 container after the E2E suite.
func TestMain(m *testing.M) {
	code := m.Run()
	if sharedStack != nil {
		sharedStack.cleanup()
	}
	os.Exit(code)
}

type skipReason struct{ reason string }

func (s skipReason) Error() string { return s.reason }

type e2eArm struct {
	kind   string
	schema string
	host   string
}

type e2eStack struct {
	url         string
	cli         string
	tempDir     string
	container   string
	arms        map[string]e2eArm
	pool        *pgxpool.Pool
	db          *sql.DB
	cleanupOnce sync.Once
}

func (s *e2eStack) cleanup() {
	s.cleanupOnce.Do(func() {
		if s.db != nil {
			_ = s.db.Close()
		}
		if s.pool != nil {
			s.pool.Close()
		}
		if s.tempDir != "" {
			_ = os.RemoveAll(s.tempDir)
		}
		if s.container != "" {
			_ = exec.Command("docker", "rm", "-f", s.container).Run()
		}
	})
}

var (
	e2eOnce     sync.Once
	sharedStack *e2eStack
	e2eErr      error
)

func ensureE2EStack(t *testing.T) *e2eStack {
	t.Helper()
	e2eOnce.Do(func() {
		sharedStack, e2eErr = buildE2EStack()
	})
	if e2eErr != nil {
		var skip skipReason
		if errors.As(e2eErr, &skip) {
			t.Skip(skip.reason)
		}
		t.Fatalf("prepare PostgreSQL 17 stack: %v", e2eErr)
	}
	return sharedStack
}

func buildE2EStack() (*e2eStack, error) {
	url := os.Getenv("HOLTFS_TEST_PG_URL")
	container := ""
	if url == "" {
		if err := exec.Command("docker", "version").Run(); err != nil {
			return nil, skipReason{reason: "docker is not available and HOLTFS_TEST_PG_URL is unset"}
		}
		suffix, err := newUUIDv4()
		if err != nil {
			return nil, err
		}
		container = "holtfs-sdkgo-e2e-" + suffix[:8]
		run := exec.Command(
			"docker", "run", "--rm", "-d", "--name", container,
			"-e", "POSTGRES_PASSWORD=postgres",
			"-p", "127.0.0.1::5432",
			"postgres:17.6-alpine",
		)
		if output, err := run.CombinedOutput(); err != nil {
			return nil, fmt.Errorf("start postgres: %w: %s", err, output)
		}
		portOutput, err := exec.Command("docker", "port", container, "5432/tcp").Output()
		if err != nil {
			_ = exec.Command("docker", "rm", "-f", container).Run()
			return nil, fmt.Errorf("resolve postgres port: %w", err)
		}
		hostPort := strings.TrimSpace(string(portOutput))
		if _, port, splitErr := net.SplitHostPort(hostPort); splitErr == nil {
			url = "postgres://postgres:postgres@127.0.0.1:" + port + "/postgres"
		} else {
			index := strings.LastIndex(hostPort, ":")
			if index < 0 {
				_ = exec.Command("docker", "rm", "-f", container).Run()
				return nil, fmt.Errorf("unexpected docker port output %q", hostPort)
			}
			url = "postgres://postgres:postgres@127.0.0.1:" + hostPort[index+1:] + "/postgres"
		}
		if err := waitForPostgres(url); err != nil {
			_ = exec.Command("docker", "rm", "-f", container).Run()
			return nil, err
		}
	}

	repoRoot, err := repositoryRoot()
	if err != nil {
		return nil, err
	}
	cli := os.Getenv("HOLTFS_CLI_BIN")
	if cli == "" {
		cli = filepath.Join(repoRoot, "target", "debug", "holtfs")
	}
	if _, statErr := os.Stat(cli); statErr != nil {
		build := exec.Command("cargo", "build", "-q", "-p", "holtfs-cli", "--locked")
		build.Dir = repoRoot
		if output, buildErr := build.CombinedOutput(); buildErr != nil {
			return nil, fmt.Errorf("build holtfs-cli: %w: %s", buildErr, output)
		}
	}

	tempDir, err := os.MkdirTemp("", "holtfs-sdk-go-pg-")
	if err != nil {
		return nil, err
	}

	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	admin, err := pgx.Connect(ctx, url)
	if err != nil {
		_ = os.RemoveAll(tempDir)
		return nil, fmt.Errorf("connect for provisioning: %w", err)
	}
	if _, err := admin.Exec(ctx, `CREATE TABLE IF NOT EXISTS public.host_orders (
		id BIGSERIAL PRIMARY KEY,
		status TEXT NOT NULL,
		priority TEXT NOT NULL,
		note TEXT
	)`); err != nil {
		_ = admin.Close(ctx)
		_ = os.RemoveAll(tempDir)
		return nil, fmt.Errorf("create host_orders: %w", err)
	}
	if _, err := admin.Exec(ctx, "TRUNCATE public.host_orders"); err != nil {
		_ = admin.Close(ctx)
		_ = os.RemoveAll(tempDir)
		return nil, fmt.Errorf("truncate host_orders: %w", err)
	}

	arms := make(map[string]e2eArm, 3)
	for _, kind := range []string{"managed", "bound-full", "bound-current-only"} {
		arm, provisionErr := provisionArm(ctx, admin, url, cli, tempDir, kind)
		if provisionErr != nil {
			_ = admin.Close(ctx)
			_ = os.RemoveAll(tempDir)
			return nil, provisionErr
		}
		arms[kind] = arm
	}
	if err := admin.Close(ctx); err != nil {
		_ = os.RemoveAll(tempDir)
		return nil, err
	}

	pool, err := pgxpool.New(context.Background(), url)
	if err != nil {
		_ = os.RemoveAll(tempDir)
		return nil, err
	}
	db, err := sql.Open("pgx", url)
	if err != nil {
		pool.Close()
		_ = os.RemoveAll(tempDir)
		return nil, err
	}
	return &e2eStack{
		url:       url,
		cli:       cli,
		tempDir:   tempDir,
		container: container,
		arms:      arms,
		pool:      pool,
		db:        db,
	}, nil
}

func repositoryRoot() (string, error) {
	working, err := os.Getwd()
	if err != nil {
		return "", err
	}
	return filepath.Dir(working), nil
}

func waitForPostgres(url string) error {
	deadline := time.Now().Add(60 * time.Second)
	var lastErr error
	for time.Now().Before(deadline) {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		connection, err := pgx.Connect(ctx, url)
		if err == nil {
			pingErr := connection.Ping(ctx)
			_ = connection.Close(ctx)
			cancel()
			if pingErr == nil {
				return nil
			}
			lastErr = pingErr
		} else {
			lastErr = err
			cancel()
		}
		time.Sleep(500 * time.Millisecond)
	}
	return fmt.Errorf("PostgreSQL at %s is not reachable: %w", url, lastErr)
}

const managedLayout = "    mode: managed"

const fullLayout = `    mode: bound
    contract_version: 1
    file_graph:
      nodes:
        table: {host}.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_revision_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
      revisions:
        table: {host}.workspace_revisions
        columns:
          id: id
          node_id: file_id
          base_revision_id: base_revision_id
          storage: storage
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          status: commit_status
          actor: actor
          created_at: created_at
      revision_metadata:
        table: {host}.workspace_revision_provenance
        columns:
          revision_id: revision_id
          integrity_status: integrity_status
          content_ownership: content_ownership
          created_at: created_at`

const currentOnlyLayout = `    mode: bound
    contract_version: 2
    revision_chain: current_only
    file_graph:
      nodes:
        table: {host}.workspace_files
        columns:
          id: id
          workspace_id: workspace_id
          parent_id: parent_file_id
          name: basename
          kind: node_kind
          current_revision_id: current_version_id
          deleted_at: deleted_at
          created_at: created_at
          modified_at: updated_at
          content_text: content
          content_key: object_key
          content_hash: content_hash
          size_bytes: size
          mime_type: mime
          actor: actor
          integrity_status: integrity_status
          content_ownership: content_ownership`

func fullDDL(host string) []string {
	files := host + ".workspace_files"
	return []string{
		"CREATE SCHEMA " + host,
		fmt.Sprintf(`CREATE TABLE %s (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      workspace_id UUID NOT NULL,
      parent_file_id UUID,
      basename TEXT NOT NULL,
      node_kind TEXT NOT NULL,
      current_revision_id UUID,
      deleted_at TIMESTAMPTZ,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      CHECK (length(basename) > 0 AND length(basename) <= 255
             AND basename NOT LIKE '%%/%%' AND basename <> '.' AND basename <> '..'),
      CHECK (node_kind IN ('file','directory')),
      FOREIGN KEY (parent_file_id) REFERENCES %s(id) ON DELETE RESTRICT,
      asset_name TEXT,
      tenant_slug TEXT NOT NULL DEFAULT 'contract'
    )`, files, files),
		fmt.Sprintf(`ALTER TABLE %s ADD CONSTRAINT workspace_files_name_no_control_chars
       CHECK (basename !~ '[\x01-\x1F\x7F]')`, files),
		fmt.Sprintf(`CREATE UNIQUE INDEX workspace_files_uniq_idx ON %s
       (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL`, files),
		fmt.Sprintf(`CREATE INDEX workspace_files_children_idx ON %s
       (workspace_id, parent_file_id) WHERE deleted_at IS NULL`, files),
		fmt.Sprintf(`CREATE INDEX workspace_files_ws_idx ON %s (workspace_id) WHERE deleted_at IS NULL`, files),
		fmt.Sprintf(`CREATE TABLE %s.workspace_revisions (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      file_id UUID NOT NULL,
      base_revision_id UUID,
      storage TEXT NOT NULL,
      content TEXT,
      object_key TEXT,
      content_hash TEXT NOT NULL,
      size BIGINT NOT NULL,
      mime TEXT NOT NULL,
      commit_status TEXT NOT NULL DEFAULT 'committed',
      actor TEXT,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      FOREIGN KEY (file_id) REFERENCES %s(id),
      CHECK (storage IN ('inline','external')),
      CHECK (size >= 0),
      CHECK (commit_status IN ('committed','staging','abandoned')),
      CHECK (storage = 'inline'   AND content IS NOT NULL AND object_key IS NULL
          OR storage = 'external' AND object_key IS NOT NULL)
    )`, host, files),
		fmt.Sprintf("CREATE INDEX workspace_revisions_file_idx ON %s.workspace_revisions (file_id, created_at DESC)", host),
		fmt.Sprintf(`ALTER TABLE %s ADD CONSTRAINT workspace_files_current_revision_fk
       FOREIGN KEY (current_revision_id) REFERENCES %s.workspace_revisions(id)`, files, host),
		fmt.Sprintf(`CREATE TABLE %s.workspace_revision_provenance (
      revision_id UUID PRIMARY KEY REFERENCES %s.workspace_revisions(id) ON DELETE RESTRICT,
      integrity_status TEXT NOT NULL,
      content_ownership TEXT NOT NULL,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      CHECK (integrity_status IN ('verified','declared')),
      CHECK (content_ownership IN ('managed','borrowed'))
    )`, host, host),
		fmt.Sprintf("CREATE INDEX workspace_provenance_integrity_idx ON %s.workspace_revision_provenance (integrity_status)", host),
		fmt.Sprintf("CREATE INDEX workspace_provenance_ownership_idx ON %s.workspace_revision_provenance (content_ownership)", host),
	}
}

func currentOnlyDDL(host string) []string {
	files := host + ".workspace_files"
	return []string{
		"CREATE SCHEMA " + host,
		fmt.Sprintf(`CREATE TABLE %s (
      id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
      workspace_id UUID NOT NULL,
      parent_file_id UUID,
      basename TEXT NOT NULL,
      node_kind TEXT NOT NULL,
      current_version_id UUID,
      deleted_at TIMESTAMPTZ,
      created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
      content TEXT,
      object_key TEXT,
      content_hash TEXT,
      size BIGINT,
      mime TEXT,
      actor TEXT,
      integrity_status TEXT,
      content_ownership TEXT,
      asset_name TEXT,
      tenant_slug TEXT NOT NULL DEFAULT 'contract',
      CHECK (length(basename) > 0 AND length(basename) <= 255
             AND basename NOT LIKE '%%/%%' AND basename <> '.' AND basename <> '..'),
      CHECK (node_kind IN ('file','directory')),
      FOREIGN KEY (parent_file_id) REFERENCES %s(id) ON DELETE RESTRICT,
      CONSTRAINT workspace_files_no_current_revision CHECK (current_version_id IS NULL),
      CONSTRAINT workspace_files_content_shape CHECK (
        (node_kind = 'directory'
          AND content IS NULL AND object_key IS NULL AND content_hash IS NULL AND size IS NULL
          AND mime IS NULL AND actor IS NULL AND integrity_status IS NULL
          AND content_ownership IS NULL)
        OR (node_kind = 'file'
          AND content_hash IS NOT NULL AND size IS NOT NULL AND mime IS NOT NULL
          AND integrity_status IS NOT NULL AND content_ownership IS NOT NULL
          AND (content IS NOT NULL) <> (object_key IS NOT NULL)
          AND size >= 0
          AND integrity_status IN ('declared','verified')
          AND content_ownership IN ('managed','borrowed')))
    )`, files, files),
		fmt.Sprintf(`ALTER TABLE %s ADD CONSTRAINT workspace_files_name_no_control_chars
       CHECK (basename !~ '[\x01-\x1F\x7F]')`, files),
		fmt.Sprintf(`CREATE UNIQUE INDEX workspace_files_uniq_idx ON %s
       (workspace_id, parent_file_id, basename) NULLS NOT DISTINCT WHERE deleted_at IS NULL`, files),
		fmt.Sprintf(`CREATE INDEX workspace_files_children_idx ON %s
       (workspace_id, parent_file_id) WHERE deleted_at IS NULL`, files),
		fmt.Sprintf("CREATE INDEX workspace_files_ws_idx ON %s (workspace_id) WHERE deleted_at IS NULL", files),
	}
}

func provisionArm(ctx context.Context, admin *pgx.Conn, url, cli, tempDir, kind string) (e2eArm, error) {
	suffix, err := newUUIDv4()
	if err != nil {
		return e2eArm{}, err
	}
	short := strings.ReplaceAll(suffix[:10], "-", "")
	identifier := strings.ReplaceAll(kind, "-", "_")
	schema := "holtfs_e2e_" + identifier + "_" + short
	host := "host_e2e_" + identifier + "_" + short
	layout := managedLayout
	switch kind {
	case "bound-full":
		host = "host_e2e_full_" + short
		for _, statement := range fullDDL(host) {
			if _, err := admin.Exec(ctx, statement); err != nil {
				return e2eArm{}, fmt.Errorf("provision %s: %w\n%s", kind, err, statement)
			}
		}
		layout = strings.ReplaceAll(fullLayout, "{host}", host)
	case "bound-current-only":
		host = "host_e2e_current_only_" + short
		for _, statement := range currentOnlyDDL(host) {
			if _, err := admin.Exec(ctx, statement); err != nil {
				return e2eArm{}, fmt.Errorf("provision %s: %w\n%s", kind, err, statement)
			}
		}
		layout = strings.ReplaceAll(currentOnlyLayout, "{host}", host)
	}
	configPath := filepath.Join(tempDir, kind+".yaml")
	config := fmt.Sprintf(`db:
  url: %s
  schema: %s
  pool_size: 4
  layout:
%s
storage:
  backend:
    kind: memory
inline_threshold: 4096
`, url, schema, layout)
	if err := os.WriteFile(configPath, []byte(config), 0o600); err != nil {
		return e2eArm{}, err
	}
	command := exec.Command(cli, "migrate", "up", "--config", configPath)
	if output, err := command.CombinedOutput(); err != nil {
		return e2eArm{}, fmt.Errorf("holtfs migrate up %s: %w: %s", kind, err, output)
	}
	return e2eArm{kind: kind, schema: schema, host: host}, nil
}

type e2eFixture struct {
	WorkspaceID          string   `json:"workspace_id"`
	Actor                string   `json:"actor"`
	Directory            string   `json:"directory"`
	File                 string   `json:"file"`
	EmptyFile            string   `json:"empty_file"`
	MissingPath          string   `json:"missing_path"`
	InvalidPaths         []string `json:"invalid_paths"`
	ContentBytes         []byte   `json:"content_bytes"`
	MimeType             string   `json:"mime_type"`
	ShellSource          string   `json:"shell_source"`
	NotFoundCode         string   `json:"not_found_code"`
	UnsupportedCode      string   `json:"unsupported_code"`
	InvalidInputCode     string   `json:"invalid_input_code"`
	InvalidPathCode      string   `json:"invalid_path_code"`
	UploadPath           string   `json:"upload_path"`
	BorrowedPath         string   `json:"borrowed_path"`
	BorrowedKey          string   `json:"borrowed_key"`
	BorrowedContentBytes []byte   `json:"borrowed_content_bytes"`
	ReservedAdoptPath    string   `json:"reserved_adopt_path"`
	ReservedAdoptKey     string   `json:"reserved_adopt_key"`
	OrphanKey            string   `json:"orphan_key"`
	OrphanContentBytes   []byte   `json:"orphan_content_bytes"`
	UndoPath             string   `json:"undo_path"`
	UndoContentBytes     []byte   `json:"undo_content_bytes"`
	UndoReplacementBytes []byte   `json:"undo_replacement_bytes"`
	UndoRevertedCount    int      `json:"undo_reverted_count"`
}

func loadE2EFixture(t *testing.T) e2eFixture {
	t.Helper()
	raw, err := os.ReadFile("../sdk-contract/fixture-v1.json")
	if err != nil {
		t.Fatalf("read fixture: %v", err)
	}
	var fixture e2eFixture
	if err := json.Unmarshal(raw, &fixture); err != nil {
		t.Fatalf("decode fixture: %v", err)
	}
	return fixture
}

func expectCode(t *testing.T, err error, code string) {
	t.Helper()
	if err == nil {
		t.Fatalf("expected %s, got nil", code)
	}
	fsErr, ok := AsError(err)
	if !ok {
		t.Fatalf("expected structured %s, got %T: %v", code, err, err)
	}
	if fsErr.Code != code {
		t.Fatalf("expected %s, got %s: %s", code, fsErr.Code, fsErr.Message)
	}
}

func openE2EClient(
	t *testing.T,
	executor Executor,
	arm e2eArm,
	workspace string,
	storage StorageBackend,
) *Client {
	t.Helper()
	threshold := int64(16)
	client, err := Open(context.Background(), Config{
		Executor:        executor,
		WorkspaceID:     workspace,
		Actor:           "agent:sdk-go/parity",
		Schema:          arm.schema,
		Storage:         storage,
		InlineThreshold: &threshold,
		Limits:          Limits{MaxOutputBytes: 1024 * 1024},
	})
	if err != nil {
		t.Fatalf("open client for %s: %v", arm.kind, err)
	}
	return client
}

func freshWorkspace(t *testing.T) string {
	t.Helper()
	workspace, err := newUUIDv4()
	if err != nil {
		t.Fatalf("uuid: %v", err)
	}
	return workspace
}

func randomHexDigest() string {
	first, _ := newUUIDv4()
	second, _ := newUUIDv4()
	digest := strings.ReplaceAll(first+second, "-", "")
	return digest[:64]
}

func TestPG17FixtureParity(t *testing.T) {
	stack := ensureE2EStack(t)
	fixture := loadE2EFixture(t)
	ctx := context.Background()
	for _, driver := range []string{"pgx", "database/sql"} {
		for _, kind := range []string{"managed", "bound-full", "bound-current-only"} {
			arm := stack.arms[kind]
			var executor Executor
			if driver == "pgx" {
				executor = PgxPoolExecutor(stack.pool)
			} else {
				executor = StdSQLDBExecutor(stack.db)
			}
			storage := NewMemoryStorage(MemoryStorageOptions{Presign: true})
			workspace := freshWorkspace(t)
			client := openE2EClient(t, executor, arm, workspace, storage)
			t.Run(driver+"/"+kind, func(t *testing.T) {
				paritySuite(t, ctx, client, storage, arm, fixture, workspace)
			})
		}
	}
}

func paritySuite(
	t *testing.T,
	ctx context.Context,
	client *Client,
	storage *MemoryStorage,
	arm e2eArm,
	fixture e2eFixture,
	workspace string,
) {
	expectedChain := RevisionChainFull
	if arm.kind == "bound-current-only" {
		expectedChain = RevisionChainCurrentOnly
	}
	if client.Capabilities().RevisionChain != expectedChain {
		t.Fatalf("expected %s chain, got %s", expectedChain, client.Capabilities().RevisionChain)
	}
	if _, err := client.Mkdir(ctx, fixture.Directory, false, WriteOptions{}); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if _, err := client.Write(ctx, fixture.File, fixture.ContentBytes, WriteOptions{MimeType: fixture.MimeType}); err != nil {
		t.Fatalf("write: %v", err)
	}
	read, err := client.Read(ctx, fixture.File)
	if err != nil || string(read.Data) != string(fixture.ContentBytes) {
		t.Fatalf("read: %v %v", err, read)
	}
	stat, err := client.Stat(ctx, fixture.File)
	if err != nil {
		t.Fatalf("stat: %v", err)
	}
	if stat.SizeBytes != int64(len(fixture.ContentBytes)) || stat.MimeType != fixture.MimeType {
		t.Fatalf("unexpected stat %+v", stat)
	}
	if _, err := client.Write(ctx, fixture.EmptyFile, []byte{}, WriteOptions{MimeType: fixture.MimeType}); err != nil {
		t.Fatalf("write empty: %v", err)
	}
	empty, err := client.Read(ctx, fixture.EmptyFile)
	if err != nil || len(empty.Data) != 0 {
		t.Fatalf("read empty: %v %v", err, empty)
	}
	for _, invalid := range fixture.InvalidPaths {
		if _, err := client.Write(ctx, invalid, []byte("x"), WriteOptions{}); !isCode(err, fixture.InvalidPathCode) {
			t.Fatalf("invalid path %q: expected %s, got %v", invalid, fixture.InvalidPathCode, err)
		}
	}
	if _, err := client.Read(ctx, fixture.MissingPath); !isCode(err, fixture.NotFoundCode) {
		t.Fatalf("missing read: expected not_found, got %v", err)
	}
	shell := NewBash(client, BashOptions{WriteMode: WriteModeDirect})
	shellResult := shell.Execute(ctx, fixture.ShellSource)
	if shellResult.ExitCode != 0 || string(shellResult.Stdout) != string(fixture.ContentBytes) {
		t.Fatalf("fixture shell: %d %q %s", shellResult.ExitCode, shellResult.Stdout, shellResult.Stderr)
	}

	if err := storage.SeedBorrowed(fixture.BorrowedKey, fixture.BorrowedContentBytes, time.Now().UTC()); err != nil {
		t.Fatalf("seed borrowed: %v", err)
	}
	adopted, err := client.Adopt(ctx, fixture.BorrowedPath, fixture.BorrowedKey, AdoptPolicyVerify(), WriteOptions{})
	if err != nil {
		t.Fatalf("adopt: %v", err)
	}
	if adopted.Kind != NodeKindFile {
		t.Fatalf("unexpected adopted node %+v", adopted)
	}
	adoptedStat, err := client.Stat(ctx, fixture.BorrowedPath)
	if err != nil {
		t.Fatalf("stat adopted: %v", err)
	}
	if adoptedStat.ContentOwnership == nil || *adoptedStat.ContentOwnership != ContentOwnershipBorrowed {
		t.Fatalf("expected borrowed ownership, got %v", adoptedStat.ContentOwnership)
	}
	borrowed, err := client.Read(ctx, fixture.BorrowedPath)
	if err != nil || string(borrowed.Data) != string(fixture.BorrowedContentBytes) {
		t.Fatalf("read borrowed: %v %v", err, borrowed)
	}
	if _, err := client.Adopt(
		ctx,
		fixture.ReservedAdoptPath,
		fixture.ReservedAdoptKey,
		AdoptPolicyDeclare(strings.Repeat("0", 64), 1),
		WriteOptions{},
	); !isCode(err, fixture.InvalidInputCode) {
		t.Fatalf("reserved adopt: expected invalid_input, got %v", err)
	}

	orphanKey := "content/" + randomHexDigest()
	if err := storage.Put(ctx, ManagedLocator(orphanKey), fixture.OrphanContentBytes, "application/octet-stream"); err != nil {
		t.Fatalf("seed orphan: %v", err)
	}
	if err := storage.SetObjectAgeForTest(orphanKey, time.Unix(0, 0).UTC()); err != nil {
		t.Fatalf("age orphan: %v", err)
	}
	report, err := client.GCOrphans(ctx, GcOptions{GracePeriodMs: 0, BatchSize: 64})
	if err != nil {
		t.Fatalf("gc: %v", err)
	}
	found := false
	for _, key := range report.DeletedKeys {
		if key == orphanKey {
			found = true
		}
	}
	if !found {
		t.Fatalf("orphan %s was not collected: %+v", orphanKey, report)
	}
	if _, err := storage.Head(ctx, ManagedLocator(orphanKey)); !isCode(err, "not_found") {
		t.Fatalf("orphan still present: %v", err)
	}
	borrowedAfter, err := client.Read(ctx, fixture.BorrowedPath)
	if err != nil || string(borrowedAfter.Data) != string(fixture.BorrowedContentBytes) {
		t.Fatalf("borrowed content was collected: %v", err)
	}

	if arm.kind == "bound-current-only" {
		parityCurrentOnly(t, ctx, client, fixture)
		return
	}
	parityFull(t, ctx, client, fixture)
}

func parityCurrentOnly(t *testing.T, ctx context.Context, client *Client, fixture e2eFixture) {
	base := freshWorkspace(t)
	if _, err := client.Write(ctx, fixture.File, []byte("pinned"), WriteOptions{BaseRevisionID: &base}); !isCode(err, fixture.UnsupportedCode) {
		t.Fatalf("current_only base write: expected unsupported, got %v", err)
	}
	if _, err := client.Savepoint(ctx); !isCode(err, fixture.UnsupportedCode) {
		t.Fatalf("current_only savepoint: expected unsupported, got %v", err)
	}
	revision := freshWorkspace(t)
	if _, err := client.Undo(ctx, fixture.File, revision, WriteOptions{}); !isCode(err, fixture.UnsupportedCode) {
		t.Fatalf("current_only undo: expected unsupported, got %v", err)
	}
	if _, err := client.ReadRevision(ctx, revision); !isCode(err, fixture.UnsupportedCode) {
		t.Fatalf("current_only read revision: expected unsupported, got %v", err)
	}

	suffix := strings.ReplaceAll(freshWorkspace(t)[:8], "-", "")
	receiptPath := "/notes/receipt-" + suffix + ".txt"
	receiptKey := "co-receipt-" + suffix
	receipt, err := client.Write(ctx, receiptPath, []byte("first receipt"), WriteOptions{MimeType: "text/plain", IdempotencyKey: receiptKey})
	if err != nil {
		t.Fatalf("receipt write: %v", err)
	}
	if receipt.CurrentRevisionID != nil {
		t.Fatalf("current_only receipt should not carry a revision id: %v", receipt.CurrentRevisionID)
	}
	movedPath := "/notes/receipt-moved-" + suffix + ".txt"
	if _, err := client.Move(ctx, receiptPath, movedPath, WriteOptions{}); err != nil {
		t.Fatalf("receipt move: %v", err)
	}
	if _, err := client.Remove(ctx, movedPath, false, WriteOptions{}); err != nil {
		t.Fatalf("receipt remove: %v", err)
	}
	replayed, err := client.Write(ctx, receiptPath, []byte("first receipt"), WriteOptions{MimeType: "text/plain", IdempotencyKey: receiptKey})
	if err != nil {
		t.Fatalf("receipt replay: %v", err)
	}
	if replayed.ID != receipt.ID {
		t.Fatalf("receipt replay returned a different node: %s != %s", replayed.ID, receipt.ID)
	}
	if _, err := client.Write(ctx, receiptPath, []byte("different payload"), WriteOptions{MimeType: "text/plain", IdempotencyKey: receiptKey}); !isCode(err, "idempotency_conflict") {
		t.Fatalf("current_only idempotency conflict: got %v", err)
	}
}

func parityFull(t *testing.T, ctx context.Context, client *Client, fixture e2eFixture) {
	suffix := strings.ReplaceAll(freshWorkspace(t)[:8], "-", "")
	editPath := "/notes/edit-" + suffix + ".txt"
	editKey := "edit-" + suffix
	if _, err := client.Write(ctx, editPath, []byte("alpha\nbeta\n"), WriteOptions{MimeType: "text/markdown"}); err != nil {
		t.Fatalf("write edit path: %v", err)
	}
	firstEdit, err := client.Edit(ctx, editPath, "alpha", "omega", WriteOptions{IdempotencyKey: editKey})
	if err != nil {
		t.Fatalf("edit: %v", err)
	}
	replayEdit, err := client.Edit(ctx, editPath, "alpha", "omega", WriteOptions{IdempotencyKey: editKey})
	if err != nil {
		t.Fatalf("edit replay: %v", err)
	}
	if replayEdit.ID != firstEdit.ID {
		t.Fatalf("edit replay returned a different node: %s != %s", replayEdit.ID, firstEdit.ID)
	}
	edited, err := client.Read(ctx, editPath)
	if err != nil || string(edited.Data) != "omega\nbeta\n" {
		t.Fatalf("edited content: %v %v", err, edited)
	}
	if _, err := client.Edit(ctx, editPath, "omega", "other", WriteOptions{IdempotencyKey: editKey}); !isCode(err, "idempotency_conflict") {
		t.Fatalf("edit idempotency conflict: got %v", err)
	}

	if _, err := client.Write(ctx, fixture.UndoPath, fixture.UndoContentBytes, WriteOptions{}); err != nil {
		t.Fatalf("write undo path: %v", err)
	}
	savepoint, err := client.Savepoint(ctx)
	if err != nil {
		t.Fatalf("savepoint: %v", err)
	}
	if _, err := client.Write(ctx, fixture.UndoPath, fixture.UndoReplacementBytes, WriteOptions{}); err != nil {
		t.Fatalf("write replacement: %v", err)
	}
	if _, err := client.Mkdir(ctx, "/undo-extra", false, WriteOptions{}); err != nil {
		t.Fatalf("mkdir undo extra: %v", err)
	}
	undoKey := "parity-undo-" + suffix
	undo, err := client.UndoTo(ctx, *savepoint, UndoToOptions{OnConflict: ConflictPolicySkip, IdempotencyKey: undoKey})
	if err != nil {
		t.Fatalf("undo to: %v", err)
	}
	if !undo.Completed {
		t.Fatalf("undo did not complete: %+v", undo)
	}
	if len(undo.Reverted) != fixture.UndoRevertedCount {
		t.Fatalf("expected %d reverted ops, got %d", fixture.UndoRevertedCount, len(undo.Reverted))
	}
	reverted, err := client.Read(ctx, fixture.UndoPath)
	if err != nil || string(reverted.Data) != string(fixture.UndoContentBytes) {
		t.Fatalf("undo content: %v %v", err, reverted)
	}
}

func TestPG17RemainingL1Surface(t *testing.T) {
	stack := ensureE2EStack(t)
	ctx := context.Background()
	for _, driver := range []string{"pgx", "database/sql"} {
		for _, kind := range []string{"managed", "bound-full", "bound-current-only"} {
			arm := stack.arms[kind]
			t.Run(driver+"/"+kind, func(t *testing.T) {
				var executor Executor
				if driver == "pgx" {
					executor = PgxPoolExecutor(stack.pool)
				} else {
					executor = StdSQLDBExecutor(stack.db)
				}
				storage := NewMemoryStorage(MemoryStorageOptions{Presign: true})
				client := openE2EClient(t, executor, arm, freshWorkspace(t), storage)
				remainingL1Suite(t, ctx, client, storage, arm)
			})
		}
	}
}

func remainingL1Suite(t *testing.T, ctx context.Context, client *Client, storage *MemoryStorage, arm e2eArm) {
	directory := "/surface"
	if _, err := client.Mkdir(ctx, directory, true, WriteOptions{}); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	payload := []byte("needle\n")
	node, err := client.Write(ctx, directory+"/a.txt", payload, WriteOptions{MimeType: "text/plain"})
	if err != nil {
		t.Fatalf("write inline: %v", err)
	}
	entries, err := client.List(ctx, directory)
	if err != nil {
		t.Fatalf("list: %v", err)
	}
	if !entryPresent(entries, directory+"/a.txt") {
		t.Fatalf("list did not return a.txt: %+v", entries)
	}
	found, err := client.Find(ctx, directory, "*.txt")
	if err != nil {
		t.Fatalf("find: %v", err)
	}
	if !entryPresent(found, directory+"/a.txt") {
		t.Fatalf("find did not return a.txt: %+v", found)
	}
	hits, err := client.Grep(ctx, "needle", directory, GrepOptions{IgnoreCase: true})
	if err != nil {
		t.Fatalf("grep: %v", err)
	}
	if len(hits) != 1 || hits[0].Line != "needle" {
		t.Fatalf("unexpected grep hits %+v", hits)
	}
	entriesLog, err := client.Log(ctx, directory+"/a.txt", 10)
	if err != nil {
		t.Fatalf("log: %v", err)
	}
	if len(entriesLog) == 0 {
		t.Fatal("expected operation log entries")
	}

	externalBytes := []byte{0, 1, 2, 255}
	if _, err := client.Write(ctx, directory+"/b.bin", externalBytes, WriteOptions{MimeType: "application/octet-stream"}); err != nil {
		t.Fatalf("write external: %v", err)
	}
	url, err := client.ReadURL(ctx, directory+"/b.bin", 60)
	if err != nil || !strings.HasPrefix(url, "memory://") {
		t.Fatalf("read url: %q %v", url, err)
	}

	if _, err := client.Write(ctx, directory+"/trash.txt", []byte("trash"), WriteOptions{MimeType: "text/plain"}); err != nil {
		t.Fatalf("write trash: %v", err)
	}
	if _, err := client.Remove(ctx, directory+"/trash.txt", false, WriteOptions{}); err != nil {
		t.Fatalf("remove trash: %v", err)
	}
	if _, err := client.Read(ctx, directory+"/trash.txt"); !isCode(err, "not_found") {
		t.Fatalf("trash should be soft-deleted: %v", err)
	}
	if err := client.Restore(ctx, directory+"/trash.txt", WriteOptions{}); err != nil {
		t.Fatalf("restore: %v", err)
	}
	if restored, err := client.Read(ctx, directory+"/trash.txt"); err != nil || string(restored.Data) != "trash" {
		t.Fatalf("restored content: %v %v", err, restored)
	}

	uploadBytes := []byte("uploaded bytes")
	uploadHash := sha256Hex(uploadBytes)
	ticket, err := client.RequestUpload(ctx, directory+"/upload.bin", UploadOptions{
		ExpectedSha256: uploadHash,
		ExpectedSize:   int64(len(uploadBytes)),
		MimeType:       "application/octet-stream",
		TTLMs:          60_000,
	})
	if err != nil {
		t.Fatalf("request upload: %v", err)
	}
	stagingKey := memoryURLKey(ticket.URL)
	if !strings.HasPrefix(stagingKey, "staging/") {
		t.Fatalf("unexpected staging key %q", stagingKey)
	}
	if err := storage.Put(ctx, ManagedLocator(stagingKey), uploadBytes, "application/octet-stream"); err != nil {
		t.Fatalf("stage upload bytes: %v", err)
	}
	uploaded, err := client.FinalizeUpload(ctx, ticket.UploadID, WriteOptions{})
	if err != nil {
		t.Fatalf("finalize upload: %v", err)
	}
	uploadedContent, err := client.Read(ctx, directory+"/upload.bin")
	if err != nil || string(uploadedContent.Data) != string(uploadBytes) {
		t.Fatalf("uploaded content: %v %v", err, uploadedContent)
	}
	if arm.kind != "bound-current-only" && uploaded.CurrentRevisionID == nil {
		t.Fatal("full upload should carry a revision id")
	}

	borrowedBytes := []byte("declared bytes")
	if err := storage.SeedBorrowed("host/declared.bin", borrowedBytes, time.Now().UTC()); err != nil {
		t.Fatalf("seed declared: %v", err)
	}
	if _, err := client.Adopt(
		ctx,
		directory+"/declared.bin",
		"host/declared.bin",
		AdoptPolicyDeclare(sha256Hex(borrowedBytes), int64(len(borrowedBytes))),
		WriteOptions{},
	); err != nil {
		t.Fatalf("adopt declared: %v", err)
	}
	declared, err := client.Read(ctx, directory+"/declared.bin")
	if err != nil || string(declared.Data) != string(borrowedBytes) {
		t.Fatalf("declared content: %v %v", err, declared)
	}

	if arm.kind == "bound-current-only" {
		return
	}
	if node.CurrentRevisionID == nil {
		t.Fatal("expected a current revision id")
	}
	revision, err := client.ReadRevision(ctx, *node.CurrentRevisionID)
	if err != nil {
		t.Fatalf("read revision: %v", err)
	}
	revisionBytes, err := client.ReadRevisionContent(ctx, revision.ID)
	if err != nil || string(revisionBytes) != string(payload) {
		t.Fatalf("revision content: %v %v", err, revisionBytes)
	}
	if _, err := client.Write(ctx, directory+"/a.txt", []byte("replacement\n"), WriteOptions{MimeType: "text/plain"}); err != nil {
		t.Fatalf("write replacement: %v", err)
	}
	if _, err := client.Undo(ctx, directory+"/a.txt", revision.ID, WriteOptions{}); err != nil {
		t.Fatalf("undo: %v", err)
	}
	undone, err := client.Read(ctx, directory+"/a.txt")
	if err != nil || string(undone.Data) != string(payload) {
		t.Fatalf("undone content: %v %v", err, undone)
	}
}

func entryPresent(entries []NodeEntry, target string) bool {
	for _, entry := range entries {
		if entry.Path == target {
			return true
		}
	}
	return false
}

func memoryURLKey(url string) string {
	key := strings.TrimPrefix(url, "memory://")
	if index := strings.Index(key, "?"); index >= 0 {
		key = key[:index]
	}
	return key
}

func countOrders(t *testing.T, ctx context.Context, stack *e2eStack, driver, note string) int64 {
	t.Helper()
	if driver == "pgx" {
		var count int64
		if err := stack.pool.QueryRow(ctx, "SELECT count(*) FROM public.host_orders WHERE note = $1", note).Scan(&count); err != nil {
			t.Fatalf("count orders: %v", err)
		}
		return count
	}
	var count int64
	if err := stack.db.QueryRowContext(ctx, "SELECT count(*) FROM public.host_orders WHERE note = $1", note).Scan(&count); err != nil {
		t.Fatalf("count orders: %v", err)
	}
	return count
}

func TestPG17HostTransactionsAndSavepointRecovery(t *testing.T) {
	stack := ensureE2EStack(t)
	ctx := context.Background()
	for _, driver := range []string{"pgx", "database/sql"} {
		for _, kind := range []string{"managed", "bound-full", "bound-current-only"} {
			arm := stack.arms[kind]
			t.Run(driver+"/"+kind, func(t *testing.T) {
				var executor Executor
				if driver == "pgx" {
					executor = PgxPoolExecutor(stack.pool)
				} else {
					executor = StdSQLDBExecutor(stack.db)
				}
				storage := NewMemoryStorage(MemoryStorageOptions{Presign: true})
				base := openE2EClient(t, executor, arm, freshWorkspace(t), storage)
				if _, err := base.Mkdir(ctx, "/tx", false, WriteOptions{}); err != nil {
					t.Fatalf("mkdir /tx: %v", err)
				}
				run := strings.ReplaceAll(freshWorkspace(t)[:8], "-", "")
				transactionSuite(t, ctx, stack, driver, base, arm, run)
			})
		}
	}
}

func transactionSuite(
	t *testing.T,
	ctx context.Context,
	stack *e2eStack,
	driver string,
	base *Client,
	arm e2eArm,
	run string,
) {
	type hostTx interface {
		exec(ctx context.Context, query string, args ...any) error
	}
	begin := func() (hostTx, *Client, func(commit bool) error) {
		if driver == "pgx" {
			tx, err := stack.pool.Begin(ctx)
			if err != nil {
				t.Fatalf("begin: %v", err)
			}
			return pgxHostTx{tx: tx}, base.WithTx(PgxTxExecutor(tx)), func(commit bool) error {
				if commit {
					return tx.Commit(ctx)
				}
				return tx.Rollback(ctx)
			}
		}
		tx, err := stack.db.BeginTx(ctx, nil)
		if err != nil {
			t.Fatalf("begin: %v", err)
		}
		return sqlHostTx{tx: tx}, base.WithTx(StdSQLTxExecutor(tx)), func(commit bool) error {
			if commit {
				return tx.Commit()
			}
			return tx.Rollback()
		}
	}
	insert := func(exec hostTx, status, priority, note string) {
		t.Helper()
		if err := exec.exec(ctx,
			"INSERT INTO public.host_orders (status, priority, note) VALUES ($1, $2, $3)",
			status, priority, note,
		); err != nil {
			t.Fatalf("insert order: %v", err)
		}
	}

	rollbackNote := arm.kind + "-" + run + "-rollback"
	exec, scoped, finish := begin()
	insert(exec, "rollback", "low", rollbackNote)
	if _, err := scoped.Write(ctx, "/tx/rollback.txt", []byte("rollback"), WriteOptions{}); err != nil {
		t.Fatalf("tx write: %v", err)
	}
	if err := finish(false); err != nil {
		t.Fatalf("rollback: %v", err)
	}
	if count := countOrders(t, ctx, stack, driver, rollbackNote); count != 0 {
		t.Fatalf("rollback left %d rows", count)
	}
	if _, err := base.Read(ctx, "/tx/rollback.txt"); !isCode(err, "not_found") {
		t.Fatalf("file survived rollback: %v", err)
	}

	commitNote := arm.kind + "-" + run + "-commit"
	exec, scoped, finish = begin()
	insert(exec, "commit", "high", commitNote)
	if _, err := scoped.Write(ctx, "/tx/commit.txt", []byte("commit"), WriteOptions{}); err != nil {
		t.Fatalf("tx write: %v", err)
	}
	if err := finish(true); err != nil {
		t.Fatalf("commit: %v", err)
	}
	if count := countOrders(t, ctx, stack, driver, commitNote); count != 1 {
		t.Fatalf("commit left %d rows", count)
	}
	if content, err := base.Read(ctx, "/tx/commit.txt"); err != nil || string(content.Data) != "commit" {
		t.Fatalf("committed file: %v %v", err, content)
	}

	recoverNote := arm.kind + "-" + run + "-recovered"
	exec, scoped, finish = begin()
	if _, err := scoped.Mkdir(ctx, "/sp", false, WriteOptions{}); err != nil {
		t.Fatalf("mkdir /sp: %v", err)
	}
	if _, err := scoped.Write(ctx, "/sp/a.txt", []byte("a"), WriteOptions{}); err != nil {
		t.Fatalf("write a: %v", err)
	}
	if _, err := scoped.Write(ctx, "/sp/b.txt", []byte("b"), WriteOptions{}); err != nil {
		t.Fatalf("write b: %v", err)
	}
	if _, err := scoped.Move(ctx, "/sp/a.txt", "/sp/b.txt", WriteOptions{}); !isCode(err, "already_exists") {
		t.Fatalf("expected already_exists, got %v", err)
	}
	if _, err := scoped.Read(ctx, "/sp/missing.txt"); !isCode(err, "not_found") {
		t.Fatalf("expected not_found, got %v", err)
	}
	if _, err := scoped.Write(ctx, "/sp/ok.txt", []byte("after-errors"), WriteOptions{}); err != nil {
		t.Fatalf("write after savepoint errors: %v", err)
	}
	insert(exec, "recovered", "high", recoverNote)
	if err := finish(true); err != nil {
		t.Fatalf("commit recovered: %v", err)
	}
	if content, err := base.Read(ctx, "/sp/ok.txt"); err != nil || string(content.Data) != "after-errors" {
		t.Fatalf("recovered file: %v %v", err, content)
	}
	if count := countOrders(t, ctx, stack, driver, recoverNote); count != 1 {
		t.Fatalf("recovered host row count %d", count)
	}
}

type pgxHostTx struct{ tx pgx.Tx }

func (p pgxHostTx) exec(ctx context.Context, query string, args ...any) error {
	_, err := p.tx.Exec(ctx, query, args...)
	return err
}

type sqlHostTx struct{ tx *sql.Tx }

func (s sqlHostTx) exec(ctx context.Context, query string, args ...any) error {
	_, err := s.tx.ExecContext(ctx, query, args...)
	return err
}

func TestPG17WorkspaceOwnershipGates(t *testing.T) {
	stack := ensureE2EStack(t)
	ctx := context.Background()
	arm := stack.arms["managed"]
	for _, driver := range []string{"pgx", "database/sql"} {
		t.Run(driver, func(t *testing.T) {
			var executor Executor
			if driver == "pgx" {
				executor = PgxPoolExecutor(stack.pool)
			} else {
				executor = StdSQLDBExecutor(stack.db)
			}
			storage := NewMemoryStorage(MemoryStorageOptions{Presign: true})
			main := openE2EClient(t, executor, arm, freshWorkspace(t), storage)
			other := openE2EClient(t, executor, arm, freshWorkspace(t), storage)
			session, err := main.Stage(ctx, 60_000, "")
			if err != nil {
				t.Fatalf("stage: %v", err)
			}
			if _, err := main.stagingMkdir(ctx, session.ID(), "/owned", true); err != nil {
				t.Fatalf("staging mkdir: %v", err)
			}
			if _, err := other.stagingInfo(ctx, session.ID()); !isCode(err, "not_found") {
				t.Fatalf("cross-workspace staging info: got %v", err)
			}
			if _, err := other.stagingCommit(ctx, session.ID(), WriteOptions{}); !isCode(err, "not_found") {
				t.Fatalf("cross-workspace staging commit: got %v", err)
			}
			if err := other.stagingAbort(ctx, session.ID()); !isCode(err, "not_found") {
				t.Fatalf("cross-workspace staging abort: got %v", err)
			}
			if err := session.Abort(ctx); err != nil {
				t.Fatalf("abort: %v", err)
			}
			if _, err := main.Mkdir(ctx, "/notes", true, WriteOptions{}); err != nil {
				t.Fatalf("mkdir notes: %v", err)
			}
			node, err := main.Write(ctx, "/notes/owner-"+strings.ReplaceAll(freshWorkspace(t)[:8], "-", "")+".txt", []byte("owned"), WriteOptions{})
			if err != nil {
				t.Fatalf("owner write: %v", err)
			}
			if node.CurrentRevisionID == nil {
				t.Fatal("expected a revision id")
			}
			if _, err := other.ReadRevision(ctx, *node.CurrentRevisionID); !isCode(err, "not_found") {
				t.Fatalf("cross-workspace revision read: got %v", err)
			}
		})
	}
}

func TestPG17AgentBashChain(t *testing.T) {
	stack := ensureE2EStack(t)
	ctx := context.Background()
	arm := stack.arms["managed"]
	for _, driver := range []string{"pgx", "database/sql"} {
		t.Run(driver, func(t *testing.T) {
			var executor Executor
			if driver == "pgx" {
				executor = PgxPoolExecutor(stack.pool)
			} else {
				executor = StdSQLDBExecutor(stack.db)
			}
			storage := NewMemoryStorage(MemoryStorageOptions{Presign: true})
			agent := openE2EClient(t, executor, arm, freshWorkspace(t), storage)
			status := "agent-open-" + strings.ReplaceAll(freshWorkspace(t)[:8], "-", "")
			insertSeedOrders(t, ctx, stack, driver, status)
			queryOrders := func(ctx context.Context, wanted string) (string, error) {
				if driver == "pgx" {
					rows, err := stack.pool.Query(ctx,
						"SELECT id, status, priority, note FROM public.host_orders WHERE status = $1 ORDER BY id",
						wanted,
					)
					if err != nil {
						return "", err
					}
					defer rows.Close()
					var builder strings.Builder
					for rows.Next() {
						var id int64
						var rowStatus, priority, note string
						if err := rows.Scan(&id, &rowStatus, &priority, &note); err != nil {
							return "", err
						}
						fmt.Fprintf(&builder, "%d\t%s\t%s\t%s\n", id, rowStatus, priority, note)
					}
					return builder.String(), rows.Err()
				}
				rows, err := stack.db.QueryContext(ctx,
					"SELECT id, status, priority, note FROM public.host_orders WHERE status = $1 ORDER BY id",
					wanted,
				)
				if err != nil {
					return "", err
				}
				defer rows.Close()
				var builder strings.Builder
				for rows.Next() {
					var id int64
					var rowStatus, priority, note string
					if err := rows.Scan(&id, &rowStatus, &priority, &note); err != nil {
						return "", err
					}
					fmt.Fprintf(&builder, "%d\t%s\t%s\t%s\n", id, rowStatus, priority, note)
				}
				return builder.String(), rows.Err()
			}

			bash := NewBash(agent, BashOptions{WriteMode: WriteModeStaging})
			if err := bash.RegisterCommand("orders", "list host orders by status", func(commandCtx context.Context, command CommandContext) (CommandResult, error) {
				wanted := "open"
				for index := 0; index < len(command.Args); index++ {
					if command.Args[index] == "--status" && index+1 < len(command.Args) {
						wanted = command.Args[index+1]
						index++
					}
				}
				output, err := queryOrders(commandCtx, wanted)
				if err != nil {
					return CommandResult{}, err
				}
				return CommandOutput(output), nil
			}); err != nil {
				t.Fatalf("register orders: %v", err)
			}
			tool := NewBashTool(bash, BashToolOptions{MaxOutputChars: 4000})
			if !strings.Contains(tool.Description(), "orders: list host orders") {
				t.Fatalf("tool prompt is missing the registered command")
			}
			if !strings.Contains(tool.Description(), "Write mode: staging") {
				t.Fatalf("tool prompt is missing the write mode")
			}

			result := tool.Execute(ctx, "orders --status "+status+" | grep priority")
			if result.ExitCode != 0 {
				t.Fatalf("orders pipeline: %s", result.Stderr)
			}
			if !strings.Contains(result.Stdout, "priority=high") || !strings.Contains(result.Stdout, "priority=low") {
				t.Fatalf("unexpected orders output %q", result.Stdout)
			}
			if strings.Contains(result.Stdout, "third") {
				t.Fatalf("orders pipeline leaked a closed order: %q", result.Stdout)
			}

			for _, command := range []string{
				"mkdir -p -- /reports",
				"echo '# Daily report' > /reports/daily.md",
				"edit -- /reports/daily.md '# Daily report' '# Daily report v2'",
			} {
				step := tool.Execute(ctx, command)
				if step.ExitCode != 0 {
					t.Fatalf("%s: %s", command, step.Stderr)
				}
			}
			diff := tool.Execute(ctx, "diff -- /reports/daily.md")
			if !strings.Contains(diff.Stdout, "+# Daily report v2") {
				t.Fatalf("unexpected staged diff %q", diff.Stdout)
			}
			if _, err := agent.Read(ctx, "/reports/daily.md"); !isCode(err, "not_found") {
				t.Fatalf("staged file was visible before commit: %v", err)
			}
			if _, err := bash.CommitStaging(ctx, WriteOptions{}); err != nil {
				t.Fatalf("commit staging: %v", err)
			}
			committed, err := agent.Read(ctx, "/reports/daily.md")
			if err != nil || string(committed.Data) != "# Daily report v2\n" {
				t.Fatalf("committed report: %v %v", err, committed)
			}

			direct := NewBash(agent, BashOptions{WriteMode: WriteModeDirect})
			savepointResult := direct.Execute(ctx, "savepoint")
			if savepointResult.ExitCode != 0 {
				t.Fatalf("savepoint: %s", savepointResult.Stderr)
			}
			token := strings.TrimSpace(string(savepointResult.Stdout))
			if result := direct.Execute(ctx, "echo oops > /reports/mistake.md"); result.ExitCode != 0 {
				t.Fatalf("write mistake: %s", result.Stderr)
			}
			if _, err := agent.Read(ctx, "/reports/mistake.md"); err != nil {
				t.Fatalf("mistake file missing before undo: %v", err)
			}
			if result := direct.Execute(ctx, "undo --to '"+token+"'"); result.ExitCode != 0 {
				t.Fatalf("undo --to: %s", result.Stderr)
			}
			if _, err := agent.Read(ctx, "/reports/mistake.md"); !isCode(err, "not_found") {
				t.Fatalf("undo --to did not remove the mistake file: %v", err)
			}
		})
	}
}

func insertSeedOrders(t *testing.T, ctx context.Context, stack *e2eStack, driver, status string) {
	t.Helper()
	statements := []struct {
		status   string
		priority string
		note     string
	}{
		{status, "priority=high", "first"},
		{status, "priority=low", "second"},
		{"closed", "priority=high", "third"},
	}
	for _, order := range statements {
		var err error
		if driver == "pgx" {
			_, err = stack.pool.Exec(ctx,
				"INSERT INTO public.host_orders (status, priority, note) VALUES ($1, $2, $3)",
				order.status, order.priority, order.note,
			)
		} else {
			_, err = stack.db.ExecContext(ctx,
				"INSERT INTO public.host_orders (status, priority, note) VALUES ($1, $2, $3)",
				order.status, order.priority, order.note,
			)
		}
		if err != nil {
			t.Fatalf("seed order: %v", err)
		}
	}
}
