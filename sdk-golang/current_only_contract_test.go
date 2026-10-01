//go:build contract

package holtfs

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"io"
	"net/http"
	"reflect"
	"strings"
	"testing"
	"time"
)

// TestCurrentOnlyLayoutContract exercises the bound current_only profile end to end
// on real PostgreSQL 17 + MinIO (0022 Phase 7 / 0019 §7): the compose
// current-only-fixture service provisions the host single table
// (sdk-golang/testdata/current_only_fixture.sql), and the client opens with
// Migrate=true — facade provisions the managed schema `holtfs_co` and claims the
// v2 layout fingerprint before the fail-closed gates run.
func TestCurrentOnlyLayoutContract(t *testing.T) {
	databaseURL := requiredEnvironment(t, "HOLTFS_TEST_DATABASE_URL")
	s3Endpoint := requiredEnvironment(t, "HOLTFS_TEST_S3_ENDPOINT")
	s3Region := requiredEnvironment(t, "HOLTFS_TEST_S3_REGION")
	s3Bucket := requiredEnvironment(t, "HOLTFS_TEST_S3_BUCKET")
	s3AccessKeyID := requiredEnvironment(t, "HOLTFS_TEST_S3_ACCESS_KEY_ID")
	s3SecretAccessKey := requiredEnvironment(t, "HOLTFS_TEST_S3_SECRET_ACCESS_KEY")
	runtimeURL := strings.Replace(databaseURL, "postgres:postgres", "holtfs_runtime:holtfs-runtime", 1)

	layout := currentOnlyLayoutFixture()
	client, err := Open(context.Background(), Config{
		Database: DatabaseConfig{
			URL:      runtimeURL,
			Schema:   "holtfs_co",
			PoolSize: 4,
			Layout:   &layout,
		},
		Storage: StorageConfig{
			Kind: StorageS3,
			S3: &S3Config{
				Endpoint:        s3Endpoint,
				Region:          s3Region,
				Bucket:          s3Bucket,
				AccessKeyID:     s3AccessKeyID,
				SecretAccessKey: s3SecretAccessKey,
				PathStyle:       true,
				Prefix:          "sdk-go-current-only/",
			},
		},
		InlineThreshold: 8,
		Migrate:         true,
	}, randomUUID(t), "agent:go/current-only-contract")
	if err != nil {
		t.Fatalf("open with current_only layout: %v", err)
	}
	t.Cleanup(func() {
		if closeErr := client.Close(); closeErr != nil {
			t.Errorf("close current_only client: %v", closeErr)
		}
	})

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	// capabilities：current_only 档位 + 真实 presign 能力。
	caps, err := client.Capabilities(ctx)
	if err != nil {
		t.Fatalf("capabilities: %v", err)
	}
	if caps.RevisionChain != RevisionCurrentOnly {
		t.Fatalf("revision chain = %q, want current_only", caps.RevisionChain)
	}
	if !caps.Presign.Get || !caps.Presign.Put {
		t.Fatalf("S3 storage must presign: %#v", caps.Presign)
	}

	// 无 base 编辑与追加（0019 §4.1）；公开 revision 字段恒为 null。
	if _, err := client.Mkdir(ctx, "/notes", false); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	written, err := client.Write(ctx, "/notes/a.txt", []byte("alpha\n"), WriteOptions{
		MimeType: "text/plain",
	})
	if err != nil {
		t.Fatalf("write: %v", err)
	}
	if written.CurrentRevisionID != nil {
		t.Fatalf("current_only write carried a revision id: %#v", written.CurrentRevisionID)
	}
	if _, err := client.Edit(ctx, "/notes/a.txt", "alpha", "omega", WriteOptions{}); err != nil {
		t.Fatalf("edit without a CAS base: %v", err)
	}
	appended, err := client.Exec(ctx, "echo beta >> /notes/a.txt")
	if err != nil || appended.Status != 0 {
		t.Fatalf("shell append on current_only: status %d err %v stderr %q",
			appended.Status, err, appended.Stderr)
	}
	content, err := client.Read(ctx, "/notes/a.txt")
	if err != nil || string(content.Data) != "omega\nbeta\n" {
		t.Fatalf("read after edit+append = %q, %v", content.Data, err)
	}

	// 降级面：显式 CAS base 与 undo/savepoint 是结构化 unsupported。
	if _, err := client.Write(ctx, "/notes/a.txt", []byte("pinned"), WriteOptions{
		BaseRevisionID: randomUUID(t),
	}); !isCode(err, "unsupported") {
		t.Fatalf("explicit base write = %v, want unsupported", err)
	}
	if _, err := client.Undo(ctx, "/notes/a.txt", randomUUID(t)); !isCode(err, "unsupported") {
		t.Fatalf("undo = %v, want unsupported", err)
	}
	if _, err := client.Savepoint(ctx); !isCode(err, "unsupported") {
		t.Fatalf("savepoint = %v, want unsupported", err)
	}

	// 首次回执重放（schema/0005 §3.2）：移动+软删除后同键重放仍得首次快照；
	// 异指纹冲突；重放不重记 op log。
	receiptKey := "go-co-receipt"
	first, err := client.Write(ctx, "/notes/receipt.txt", []byte("first receipt"), WriteOptions{
		MimeType:       "text/plain",
		IdempotencyKey: receiptKey,
	})
	if err != nil {
		t.Fatalf("keyed write: %v", err)
	}
	ops, err := client.Log(ctx, "", 50)
	if err != nil {
		t.Fatalf("log before replays: %v", err)
	}
	keyedBefore := countIdempotencyKey(ops, receiptKey)
	if _, err := client.Move(ctx, "/notes/receipt.txt", "/notes/receipt-moved.txt"); err != nil {
		t.Fatalf("move after the keyed write: %v", err)
	}
	if _, err := client.Remove(ctx, "/notes/receipt-moved.txt", false); err != nil {
		t.Fatalf("remove after the keyed write: %v", err)
	}
	replayed, err := client.Write(ctx, "/notes/receipt.txt", []byte("first receipt"), WriteOptions{
		MimeType:       "text/plain",
		IdempotencyKey: receiptKey,
	})
	if err != nil {
		t.Fatalf("receipt replay after move+delete: %v", err)
	}
	if replayed.ID != first.ID || replayed.CurrentRevisionID != nil {
		t.Fatalf("receipt replay = %#v, want the first snapshot", replayed)
	}
	if _, err := client.Write(ctx, "/notes/receipt.txt", []byte("changed payload"), WriteOptions{
		MimeType:       "text/plain",
		IdempotencyKey: receiptKey,
	}); !isCode(err, "idempotency_conflict") {
		t.Fatalf("changed payload under one key = %v, want idempotency_conflict", err)
	}
	ops, err = client.Log(ctx, "", 50)
	if err != nil {
		t.Fatalf("log after replays: %v", err)
	}
	if countIdempotencyKey(ops, receiptKey) != keyedBefore {
		t.Fatalf("replays or conflicts appended to the op log")
	}

	// staging：写 + commit + 重放（0019 §4：staged 状态在 managed 协调表，可用）。
	session, _, err := client.Stage(ctx, 5*time.Minute, "go-co-stage")
	if err != nil {
		t.Fatalf("stage: %v", err)
	}
	if _, err := session.Write(ctx, "/notes/staged.txt", []byte("staged body"), WriteOptions{
		MimeType: "text/plain",
	}); err != nil {
		t.Fatalf("staged write: %v", err)
	}
	committed, err := session.Commit(ctx)
	if err != nil {
		t.Fatalf("staged commit: %v", err)
	}
	if len(committed.Operations) != 1 {
		t.Fatalf("staged commit operations = %d, want 1", len(committed.Operations))
	}
	replayedCommit, err := session.Commit(ctx)
	if err != nil || !reflect.DeepEqual(replayedCommit, committed) {
		t.Fatalf("staged commit replay = %v, %v", replayedCommit, err)
	}
	stagedContent, err := client.Read(ctx, "/notes/staged.txt")
	if err != nil || string(stagedContent.Data) != "staged body" {
		t.Fatalf("read staged result = %q, %v", stagedContent.Data, err)
	}

	// upload：presign PUT + finalize + 重放（真实 MinIO）。
	uploadPayload := []byte("browser upload through current_only\n")
	uploadDigest := sha256.Sum256(uploadPayload)
	ticket, err := client.RequestUpload(ctx, "/notes/upload.txt", UploadOptions{
		ExpectedSHA256: hex.EncodeToString(uploadDigest[:]),
		ExpectedSize:   uint64(len(uploadPayload)),
		MimeType:       "text/plain",
		TTL:            time.Minute,
	})
	if err != nil {
		t.Fatalf("request upload: %v", err)
	}
	putRequest, err := http.NewRequestWithContext(
		ctx, http.MethodPut, ticket.URL, bytes.NewReader(uploadPayload),
	)
	if err != nil {
		t.Fatalf("construct presigned PUT: %v", err)
	}
	for name, value := range ticket.Headers {
		putRequest.Header.Set(name, value)
	}
	putResponse, err := http.DefaultClient.Do(putRequest)
	if err != nil {
		t.Fatalf("perform presigned PUT: %v", err)
	}
	if closeErr := putResponse.Body.Close(); closeErr != nil {
		t.Fatalf("close presigned PUT response: %v", closeErr)
	}
	if putResponse.StatusCode < 200 || putResponse.StatusCode >= 300 {
		t.Fatalf("presigned PUT status = %d", putResponse.StatusCode)
	}
	finalized, err := client.FinalizeUpload(ctx, ticket.UploadID)
	if err != nil {
		t.Fatalf("finalize upload: %v", err)
	}
	if finalized.CurrentRevisionID != nil {
		t.Fatalf("current_only finalize carried a revision id: %#v", finalized.CurrentRevisionID)
	}
	replayedFinalize, err := client.FinalizeUpload(ctx, ticket.UploadID)
	if err != nil || replayedFinalize.ID != finalized.ID {
		t.Fatalf("finalize replay = %#v, %v", replayedFinalize, err)
	}
	uploadedContent, err := client.Read(ctx, "/notes/upload.txt")
	if err != nil || !bytes.Equal(uploadedContent.Data, uploadPayload) {
		t.Fatalf("read finalized upload = %#v, %v", uploadedContent, err)
	}

	// presign GET round-trip（read_url 在具能力 storage 上真实执行）。
	readURL, err := client.ReadURL(ctx, "/notes/upload.txt", time.Minute)
	if err != nil {
		t.Fatalf("read_url: %v", err)
	}
	getResponse, err := http.DefaultClient.Get(readURL)
	if err != nil {
		t.Fatalf("perform presigned GET: %v", err)
	}
	defer func() {
		if closeErr := getResponse.Body.Close(); closeErr != nil {
			t.Errorf("close presigned GET response: %v", closeErr)
		}
	}()
	readBack, err := io.ReadAll(io.LimitReader(getResponse.Body, 1<<20))
	if err != nil {
		t.Fatalf("read presigned GET body: %v", err)
	}
	if getResponse.StatusCode != http.StatusOK || !bytes.Equal(readBack, uploadPayload) {
		t.Fatalf("presigned GET = status %d body %q", getResponse.StatusCode, readBack)
	}
}

func countIdempotencyKey(entries []OpEntry, key string) int {
	count := 0
	for _, entry := range entries {
		if entry.IdempotencyKey != nil && *entry.IdempotencyKey == key {
			count++
		}
	}
	return count
}
