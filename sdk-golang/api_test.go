//go:build linux && amd64 && cgo

package holtfs

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestCompleteTreeHistoryAndIOHelpers(t *testing.T) {
	client := openTestClient(t)
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close client: %v", err)
		}
	})
	ctx := context.Background()

	directory, err := client.Mkdir(ctx, "/notes", true)
	if err != nil || directory.Kind != NodeDirectory {
		t.Fatalf("mkdir = %#v, %v", directory, err)
	}
	initial, err := client.WriteFrom(
		ctx,
		"/notes/one.txt",
		bytes.NewBufferString("alpha needle\nsecond line\n"),
		WriteOptions{MimeType: "text/plain", IdempotencyKey: "api-initial"},
	)
	if err != nil || initial.CurrentRevisionID == nil {
		t.Fatalf("write from = %#v, %v", initial, err)
	}
	initialRevision := *initial.CurrentRevisionID

	edited, err := client.Edit(
		ctx,
		"/notes/one.txt",
		"alpha",
		"omega",
		WriteOptions{BaseRevisionID: initialRevision, IdempotencyKey: "api-edit"},
	)
	if err != nil || edited.CurrentRevisionID == nil || *edited.CurrentRevisionID == initialRevision {
		t.Fatalf("edit = %#v, %v", edited, err)
	}
	hits, err := client.Grep(ctx, "/notes", "NEEDLE", true)
	if err != nil || len(hits) != 1 || hits[0].LineNumber != 1 {
		t.Fatalf("grep = %#v, %v", hits, err)
	}
	entries, err := client.List(ctx, "/notes")
	if err != nil || len(entries) != 1 || entries[0].Path != "/notes/one.txt" {
		t.Fatalf("list = %#v, %v", entries, err)
	}
	found, err := client.Find(ctx, "/", "*.txt")
	if err != nil || len(found) != 1 {
		t.Fatalf("find = %#v, %v", found, err)
	}
	stat, err := client.Stat(ctx, "/notes/one.txt")
	if err != nil || stat.CurrentRevisionID == nil || stat.MimeType != "text/plain" {
		t.Fatalf("stat = %#v, %v", stat, err)
	}
	log, err := client.Log(ctx, "/notes/one.txt", 10)
	if err != nil || len(log) < 2 {
		t.Fatalf("log = %#v, %v", log, err)
	}

	moved, err := client.Move(ctx, "/notes/one.txt", "/notes/moved.txt")
	if err != nil || moved.ID != initial.ID {
		t.Fatalf("move = %#v, %v", moved, err)
	}
	affected, err := client.Remove(ctx, "/notes/moved.txt", false)
	if err != nil || affected != 1 {
		t.Fatalf("remove = %d, %v", affected, err)
	}
	if err := client.Restore(ctx, "/notes/moved.txt"); err != nil {
		t.Fatalf("restore: %v", err)
	}
	undone, err := client.Undo(ctx, "/notes/moved.txt", initialRevision)
	if err != nil || undone.BaseRevisionID == nil {
		t.Fatalf("undo = %#v, %v", undone, err)
	}
	var output bytes.Buffer
	info, err := client.ReadTo(ctx, "/notes/moved.txt", &output)
	if err != nil || info.MimeType != "text/plain" || output.String() != "alpha needle\nsecond line\n" {
		t.Fatalf("read to = %#v, %q, %v", info, output.String(), err)
	}
	if _, err := client.ReadURL(ctx, "/notes/moved.txt", time.Minute); !isCode(err, "invalid_input") {
		t.Fatalf("inline read URL error = %v, want invalid_input", err)
	}
}

func TestStagingCommitAbortAndVisibility(t *testing.T) {
	client := openTestClient(t)
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close client: %v", err)
		}
	})
	ctx := context.Background()

	session, info, err := client.Stage(ctx, 5*time.Minute, "stage-api")
	if err != nil || session.ID() == "" || info.Status != "open" {
		t.Fatalf("stage = %#v, %#v, %v", session, info, err)
	}
	if _, err := session.Mkdir(ctx, "/staged", true); err != nil {
		t.Fatalf("stage mkdir: %v", err)
	}
	record, err := session.Write(
		ctx,
		"/staged/file.txt",
		[]byte("staged content"),
		WriteOptions{MimeType: "text/plain"},
	)
	if err != nil || record.Ordinal != 1 || record.Operation.Kind != "write" {
		t.Fatalf("stage write = %#v, %v", record, err)
	}
	if _, err := client.Read(ctx, "/staged/file.txt"); !isCode(err, "not_found") {
		t.Fatalf("staged write became visible early: %v", err)
	}
	commit, err := session.Commit(ctx)
	if err != nil || len(commit.Operations) != 2 {
		t.Fatalf("stage commit = %#v, %v", commit, err)
	}
	replayed, err := session.Commit(ctx)
	if err != nil || replayed.SessionID != commit.SessionID {
		t.Fatalf("stage replay = %#v, %v", replayed, err)
	}
	content, err := client.Read(ctx, "/staged/file.txt")
	if err != nil || string(content.Data) != "staged content" {
		t.Fatalf("committed staged read = %#v, %v", content, err)
	}

	for path, content := range map[string]string{
		"/stage-edit.txt":    "edit before",
		"/stage-move.txt":    "move me",
		"/stage-remove.txt":  "remove me",
		"/stage-restore.txt": "restore me",
	} {
		if _, err := client.Write(ctx, path, []byte(content), WriteOptions{MimeType: "text/plain"}); err != nil {
			t.Fatalf("create %s staging fixture: %v", path, err)
		}
	}
	if _, err := client.Remove(ctx, "/stage-restore.txt", false); err != nil {
		t.Fatalf("soft-delete staging restore fixture: %v", err)
	}
	mutations, _, err := client.Stage(ctx, time.Minute, "stage-mutations")
	if err != nil {
		t.Fatalf("create mutation session: %v", err)
	}
	if _, err := mutations.Edit(ctx, "/stage-edit.txt", "before", "after", WriteOptions{}); err != nil {
		t.Fatalf("stage edit: %v", err)
	}
	if _, err := mutations.Move(ctx, "/stage-move.txt", "/stage-moved.txt"); err != nil {
		t.Fatalf("stage move: %v", err)
	}
	if _, err := mutations.Remove(ctx, "/stage-remove.txt", false); err != nil {
		t.Fatalf("stage remove: %v", err)
	}
	if _, err := mutations.Restore(ctx, "/stage-restore.txt"); err != nil {
		t.Fatalf("stage restore: %v", err)
	}
	mutationCommit, err := mutations.Commit(ctx)
	if err != nil || len(mutationCommit.Operations) != 4 {
		t.Fatalf("commit staging mutations = %#v, %v", mutationCommit, err)
	}
	for path, expected := range map[string]string{
		"/stage-edit.txt":    "edit after",
		"/stage-moved.txt":   "move me",
		"/stage-restore.txt": "restore me",
	} {
		content, readErr := client.Read(ctx, path)
		if readErr != nil || string(content.Data) != expected {
			t.Fatalf("staging mutation result %s = %#v, %v", path, content, readErr)
		}
	}
	if _, err := client.Read(ctx, "/stage-remove.txt"); !isCode(err, "not_found") {
		t.Fatalf("staged remove remained visible: %v", err)
	}

	aborted, _, err := client.Stage(ctx, time.Minute, "stage-abort")
	if err != nil {
		t.Fatalf("create abort session: %v", err)
	}
	if err := aborted.Abort(ctx); err != nil {
		t.Fatalf("abort session: %v", err)
	}
	abortedInfo, err := aborted.Info(ctx)
	if err != nil || abortedInfo.Status != "aborted" {
		t.Fatalf("aborted info = %#v, %v", abortedInfo, err)
	}
}

func TestReaderHelperEnforcesConfiguredLimit(t *testing.T) {
	databasePath := filepath.ToSlash(filepath.Join(t.TempDir(), "limited.db"))
	client, err := Open(context.Background(), Config{
		Database: DatabaseConfig{URL: "sqlite://" + databasePath + "?mode=rwc"},
		Storage:  StorageConfig{Kind: StorageMemory},
		Limits:   Limits{MaxFileSize: 4},
		Migrate:  true,
	}, loadSDKContractFixture(t).WorkspaceID, "agent:go/io-limit")
	if err != nil {
		t.Fatalf("open limited client: %v", err)
	}
	t.Cleanup(func() {
		if closeErr := client.Close(); closeErr != nil {
			t.Errorf("close limited client: %v", closeErr)
		}
	})
	_, err = client.WriteFrom(
		context.Background(),
		"/too-large.bin",
		bytes.NewReader([]byte("12345")),
		WriteOptions{},
	)
	if !isCode(err, "quota_exceeded") {
		t.Fatalf("oversized reader error = %v", err)
	}
	_, err = client.Read(context.Background(), "/too-large.bin")
	if !isCode(err, "not_found") {
		t.Fatalf("oversized helper performed partial write: %v", err)
	}
}

func TestAdoptGcAndUnsupportedUploadContract(t *testing.T) {
	fixture := loadSDKContractFixture(t)
	storageRoot := t.TempDir()
	writeStorageFixture(t, storageRoot, fixture.BorrowedKey, fixture.BorrowedContent)
	writeStorageFixture(t, storageRoot, fixture.OrphanKey, fixture.OrphanContent)
	databasePath := filepath.ToSlash(filepath.Join(t.TempDir(), "lifecycle.db"))
	client, err := Open(context.Background(), Config{
		Database:        DatabaseConfig{URL: "sqlite://" + databasePath + "?mode=rwc"},
		Storage:         StorageConfig{Kind: StorageLocal, LocalRoot: storageRoot},
		InlineThreshold: 1,
		Migrate:         true,
	}, fixture.WorkspaceID, fixture.Actor)
	if err != nil {
		t.Fatalf("open local-storage client: %v", err)
	}
	t.Cleanup(func() {
		if closeErr := client.Close(); closeErr != nil {
			t.Errorf("close local-storage client: %v", closeErr)
		}
	})
	if _, mkdirErr := client.Mkdir(context.Background(), fixture.Directory, true); mkdirErr != nil {
		t.Fatalf("create lifecycle fixture directory: %v", mkdirErr)
	}

	_, err = client.RequestUpload(context.Background(), fixture.UploadPath, UploadOptions{
		ExpectedSHA256: fixture.OrphanKey[len("content/"):],
		ExpectedSize:   uint64(len(fixture.OrphanContent)),
		MimeType:       fixture.MimeType,
		TTL:            time.Minute,
	})
	if !isCode(err, fixture.UnsupportedCode) {
		t.Fatalf("local upload error = %v, want %s", err, fixture.UnsupportedCode)
	}
	if _, err = client.FinalizeUpload(context.Background(), "not-a-uuid"); !isCode(err, fixture.InvalidInputCode) {
		t.Fatalf("invalid upload id error = %v, want %s", err, fixture.InvalidInputCode)
	}
	adopted, err := client.Adopt(
		context.Background(),
		fixture.BorrowedPath,
		fixture.BorrowedKey,
		VerifyAdopt(),
		WriteOptions{MimeType: fixture.MimeType},
	)
	if err != nil || adopted.CurrentRevisionID == nil {
		t.Fatalf("adopt borrowed fixture = %#v, %v", adopted, err)
	}
	content, err := client.Read(context.Background(), fixture.BorrowedPath)
	if err != nil || !bytes.Equal(content.Data, fixture.BorrowedContent) {
		t.Fatalf("read borrowed fixture = %#v, %v", content, err)
	}
	_, err = client.Adopt(
		context.Background(),
		fixture.ReservedAdoptPath,
		fixture.ReservedAdoptKey,
		DeclareAdopt("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 1),
		WriteOptions{},
	)
	if !isCode(err, fixture.InvalidInputCode) {
		t.Fatalf("reserved adopt error = %v, want %s", err, fixture.InvalidInputCode)
	}

	time.Sleep(2 * time.Millisecond)
	dryRun, err := client.GCOrphans(context.Background(), GcOptions{
		GracePeriod: time.Nanosecond,
		BatchSize:   16,
		DryRun:      true,
	})
	if err != nil || !stringSliceContains(dryRun.WouldDeleteKeys, fixture.OrphanKey) {
		t.Fatalf("GC dry run = %#v, %v", dryRun, err)
	}
	report, err := client.GCOrphans(context.Background(), GcOptions{
		GracePeriod: time.Nanosecond,
		BatchSize:   16,
	})
	if err != nil || !stringSliceContains(report.DeletedKeys, fixture.OrphanKey) {
		t.Fatalf("GC execute = %#v, %v", report, err)
	}
	if _, statErr := os.Stat(filepath.Join(storageRoot, filepath.FromSlash(fixture.OrphanKey))); !errors.Is(statErr, os.ErrNotExist) {
		t.Fatalf("orphan object still exists or cannot be inspected: %v", statErr)
	}
}

func writeStorageFixture(t *testing.T, root string, key string, content []byte) {
	t.Helper()
	path := filepath.Join(root, filepath.FromSlash(key))
	if err := os.MkdirAll(filepath.Dir(path), 0o750); err != nil {
		t.Fatalf("create storage fixture directory: %v", err)
	}
	if err := os.WriteFile(path, content, 0o640); err != nil {
		t.Fatalf("write storage fixture: %v", err)
	}
}

func stringSliceContains(values []string, expected string) bool {
	for _, value := range values {
		if value == expected {
			return true
		}
	}
	return false
}

func isCode(err error, code string) bool {
	var failure *FsError
	return errors.As(err, &failure) && failure.Code == code
}
