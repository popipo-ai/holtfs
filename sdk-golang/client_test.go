//go:build linux && amd64 && cgo

package holtfs

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type sdkContractFixture struct {
	Version           uint32   `json:"version"`
	WorkspaceID       string   `json:"workspace_id"`
	Actor             string   `json:"actor"`
	Directory         string   `json:"directory"`
	File              string   `json:"file"`
	EmptyFile         string   `json:"empty_file"`
	MissingPath       string   `json:"missing_path"`
	InvalidPaths      []string `json:"invalid_paths"`
	ContentBytes      []byte   `json:"content_bytes"`
	MimeType          string   `json:"mime_type"`
	ShellSource       string   `json:"shell_source"`
	NotFoundCode      string   `json:"not_found_code"`
	UnsupportedCode   string   `json:"unsupported_code"`
	InvalidInputCode  string   `json:"invalid_input_code"`
	InvalidPathCode   string   `json:"invalid_path_code"`
	UploadPath        string   `json:"upload_path"`
	BorrowedPath      string   `json:"borrowed_path"`
	BorrowedKey       string   `json:"borrowed_key"`
	BorrowedContent   []byte   `json:"borrowed_content_bytes"`
	ReservedAdoptPath string   `json:"reserved_adopt_path"`
	ReservedAdoptKey  string   `json:"reserved_adopt_key"`
	OrphanKey         string   `json:"orphan_key"`
	OrphanContent     []byte   `json:"orphan_content_bytes"`
	UndoPath          string   `json:"undo_path"`
	UndoContent       []byte   `json:"undo_content_bytes"`
	UndoReplacement   []byte   `json:"undo_replacement_bytes"`
	UndoRevertedCount int      `json:"undo_reverted_count"`
	// CapabilitiesRevisionChain 是 open 期合成的档位期望（0022 D-impl-8：四端同 fixture 断言）。
	CapabilitiesRevisionChain string `json:"capabilities_revision_chain"`
	// OssConfig 是 OSS 配置变体（0023 D-impl-9：公开字段占位值，四端同 PR 解码）。
	OssConfig sdkFixtureOssConfig `json:"oss_config"`
	// OssFfiProjection 是 oss_config 期望的 FFI 传输投影（四端编码结果逐键相等）。
	OssFfiProjection map[string]string `json:"oss_ffi_projection"`
}

// sdkFixtureOssConfig 是 fixture 的 OSS 配置块（DTO 公开字段；secret 也是占位值）。
type sdkFixtureOssConfig struct {
	Endpoint               string `json:"endpoint"`
	PresignEndpoint        string `json:"presign_endpoint"`
	Bucket                 string `json:"bucket"`
	AccessKeyID            string `json:"access_key_id"`
	AccessKeySecret        string `json:"access_key_secret"`
	SecurityToken          string `json:"security_token"`
	ManagedPrefix          string `json:"managed_prefix"`
	AddressingStyle        string `json:"addressing_style"`
	PresignAddressingStyle string `json:"presign_addressing_style"`
}

func TestVerticalFacade(t *testing.T) {
	fixture := loadSDKContractFixture(t)
	client := openTestClient(t)
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close client: %v", err)
		}
	})

	ctx := context.Background()
	if _, err := client.Mkdir(ctx, fixture.Directory, true); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	written := bytes.Clone(fixture.ContentBytes)
	if _, err := client.Write(ctx, fixture.File, written, WriteOptions{
		MimeType:       fixture.MimeType,
		IdempotencyKey: "go-vertical-write",
	}); err != nil {
		t.Fatalf("write: %v", err)
	}
	written[0] = 'X'

	content, err := client.Read(ctx, fixture.File)
	if err != nil {
		t.Fatalf("read: %v", err)
	}
	want := fixture.ContentBytes
	if !bytes.Equal(content.Data, want) {
		t.Fatalf("read bytes = %v, want %v", content.Data, want)
	}

	// 0019 §6 parity：open 期合成的 capabilities 与 fixture 期望一致（0022 D-impl-8）。
	capabilities, err := client.Capabilities(ctx)
	if err != nil {
		t.Fatalf("capabilities: %v", err)
	}
	if capabilities.RevisionChain != RevisionChain(fixture.CapabilitiesRevisionChain) {
		t.Fatalf("capabilities revision chain = %q, want %q",
			capabilities.RevisionChain, fixture.CapabilitiesRevisionChain)
	}
	if capabilities.Presign.Get || capabilities.Presign.Put {
		t.Fatalf("memory storage must not presign: %#v", capabilities.Presign)
	}
	if content.MimeType != fixture.MimeType || content.Inline {
		t.Fatalf("read metadata = mime %q inline %t", content.MimeType, content.Inline)
	}
	content.Data[0] = 'Y'
	again, err := client.Read(ctx, fixture.File)
	if err != nil {
		t.Fatalf("read owned copy: %v", err)
	}
	if !bytes.Equal(again.Data, want) {
		t.Fatalf("mutating returned bytes changed stored content: %v", again.Data)
	}

	// FFI-01: empty buffers round-trip losslessly across the bridge.
	if _, err := client.Write(ctx, fixture.EmptyFile, []byte{}, WriteOptions{
		MimeType: fixture.MimeType,
	}); err != nil {
		t.Fatalf("write empty: %v", err)
	}
	empty, err := client.Read(ctx, fixture.EmptyFile)
	if err != nil {
		t.Fatalf("read empty: %v", err)
	}
	if len(empty.Data) != 0 || empty.MimeType != fixture.MimeType {
		t.Fatalf("empty round trip = %d bytes, mime %q", len(empty.Data), empty.MimeType)
	}

	shell, err := client.Exec(ctx, fixture.ShellSource)
	if err != nil {
		t.Fatalf("shell exec: %v", err)
	}
	if shell.Status != 0 || shell.Stderr != "" || !bytes.Equal(shell.Stdout, want) {
		t.Fatalf("shell result = status %d stdout %v stderr %q", shell.Status, shell.Stdout, shell.Stderr)
	}
}

// 0013 parity: savepoint → write batch → undo_to → identical report shape on every SDK.
func TestSavepointUndoParity(t *testing.T) {
	fixture := loadSDKContractFixture(t)
	client := openTestClient(t)
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close client: %v", err)
		}
	})

	ctx := context.Background()
	if _, err := client.Mkdir(ctx, fixture.Directory, true); err != nil {
		t.Fatalf("mkdir: %v", err)
	}
	if _, err := client.Write(ctx, fixture.File, fixture.ContentBytes, WriteOptions{
		MimeType: fixture.MimeType,
	}); err != nil {
		t.Fatalf("write pre-watermark content: %v", err)
	}

	savepoint, err := client.Savepoint(ctx)
	if err != nil {
		t.Fatalf("savepoint: %v", err)
	}
	if savepoint.Workspace != fixture.WorkspaceID || savepoint.Watermark == "" {
		t.Fatalf("savepoint token = %#v", savepoint)
	}
	if _, err := client.Write(ctx, fixture.UndoPath, fixture.UndoContent, WriteOptions{
		MimeType: fixture.MimeType,
	}); err != nil {
		t.Fatalf("write undo content: %v", err)
	}
	if _, err := client.Write(ctx, fixture.UndoPath, fixture.UndoReplacement, WriteOptions{
		MimeType: fixture.MimeType,
	}); err != nil {
		t.Fatalf("rewrite undo content: %v", err)
	}

	options := UndoOptions{IdempotencyKey: "go-undo-parity"}
	report, err := client.UndoTo(ctx, savepoint, options)
	if err != nil {
		t.Fatalf("undo_to: %v", err)
	}
	if !report.Completed || len(report.Conflicts) != 0 {
		t.Fatalf("undo report = %#v", report)
	}
	if len(report.Reverted) != fixture.UndoRevertedCount {
		t.Fatalf("reverted = %d, want %d", len(report.Reverted), fixture.UndoRevertedCount)
	}
	for _, reverted := range report.Reverted {
		if reverted.SourceLogID == "" || reverted.Operation == "" || reverted.NodeID == nil {
			t.Fatalf("reverted entry missing fields: %#v", reverted)
		}
		if reverted.CompensationIdempotencyKey == nil ||
			!strings.HasPrefix(*reverted.CompensationIdempotencyKey, "go-undo-parity:undo-comp:") {
			t.Fatalf("compensation key = %#v", reverted.CompensationIdempotencyKey)
		}
	}

	replayed, err := client.UndoTo(ctx, savepoint, options)
	if err != nil {
		t.Fatalf("undo_to replay: %v", err)
	}
	if !reflect.DeepEqual(replayed, report) {
		t.Fatalf("replay = %#v, want first report %#v", replayed, report)
	}

	_, err = client.Read(ctx, fixture.UndoPath)
	var failure *FsError
	if !errors.As(err, &failure) || failure.Code != fixture.NotFoundCode {
		t.Fatalf("undo_path after undo = %v, want %s", err, fixture.NotFoundCode)
	}
	content, err := client.Read(ctx, fixture.File)
	if err != nil || !bytes.Equal(content.Data, fixture.ContentBytes) {
		t.Fatalf("pre-watermark content changed: %v, %v", content, err)
	}

	if _, err := client.UndoTo(ctx, savepoint, UndoOptions{OnConflict: "merge"}); !isCode(err, "invalid_input") {
		t.Fatalf("unknown conflict policy error = %v, want invalid_input", err)
	}
}

func TestStructuredErrorAndLifecycle(t *testing.T) {
	fixture := loadSDKContractFixture(t)
	client := openTestClient(t)

	_, err := client.Read(context.Background(), fixture.MissingPath)
	var failure *FsError
	if !errors.As(err, &failure) {
		t.Fatalf("read error type = %T, want *FsError", err)
	}
	if failure.Code != fixture.NotFoundCode || failure.Message == "" || failure.Hint == nil || failure.Path == nil {
		t.Fatalf("incomplete structured error: %#v", failure)
	}
	if *failure.Path != fixture.MissingPath || failure.Retryable {
		t.Fatalf("unexpected structured error fields: %#v", failure)
	}
	for _, invalidPath := range fixture.InvalidPaths {
		_, err = client.Mkdir(context.Background(), invalidPath, true)
		if !isCode(err, fixture.InvalidPathCode) {
			t.Fatalf("invalid path %q error = %v, want %s", invalidPath, err, fixture.InvalidPathCode)
		}
	}

	if err := client.Close(); err != nil {
		t.Fatalf("first close: %v", err)
	}
	if err := client.Close(); err != nil {
		t.Fatalf("second close: %v", err)
	}
	if _, err := client.Mkdir(context.Background(), "/after-close", true); !errors.Is(err, ErrClosed) {
		t.Fatalf("post-close error = %v, want ErrClosed", err)
	}
}

func TestOpenPropagatesBridgeFailure(t *testing.T) {
	databasePath := filepath.ToSlash(filepath.Join(t.TempDir(), "unprovisioned.db"))
	client, err := Open(context.Background(), Config{
		Database: DatabaseConfig{URL: "sqlite://" + databasePath + "?mode=rwc"},
		Storage:  StorageConfig{Kind: StorageMemory},
		Migrate:  false,
	}, loadSDKContractFixture(t).WorkspaceID, "agent:go/open-failure")
	if client != nil {
		t.Fatal("failed open returned a client")
	}
	var failure *FsError
	if !errors.As(err, &failure) || failure.Code != "schema_missing" {
		t.Fatalf("open error = %#v, want structured schema_missing", err)
	}
}

func TestPreCancelledContextDoesNotStartWork(t *testing.T) {
	client := openTestClient(t)
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close client: %v", err)
		}
	})

	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := client.Mkdir(ctx, "/cancelled", true); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled mkdir error = %v", err)
	}
	_, err := client.Read(context.Background(), "/cancelled")
	var failure *FsError
	if !errors.As(err, &failure) || failure.Code != "not_found" {
		t.Fatalf("cancelled operation created a directory: %v", err)
	}
}

// LIFE-02/03 through the public API: cancel a large whole-file write while the native
// side is in flight; the call returns context.Canceled after settlement, no partial
// revision becomes visible, and the client stays usable.
func TestMidFlightCancellationLeavesNoVisibleRevision(t *testing.T) {
	client := openTestClient(t)
	t.Cleanup(func() {
		if err := client.Close(); err != nil {
			t.Errorf("close client: %v", err)
		}
	})

	ctx, cancel := context.WithCancel(context.Background())
	payload := bytes.Repeat([]byte{0x78}, 64*1024*1024)
	started := make(chan struct{})
	result := make(chan error, 1)
	go func() {
		close(started)
		_, err := client.Write(ctx, "/cancelled-mid-flight.bin", payload, WriteOptions{
			MimeType: "application/octet-stream",
		})
		result <- err
	}()
	<-started
	// Let the write cross into the native side; 64 MiB of hashing/copying dominates
	// this delay by an order of magnitude, so the cancel lands mid-flight.
	time.Sleep(5 * time.Millisecond)
	cancel()
	if err := <-result; !errors.Is(err, context.Canceled) {
		t.Fatalf("mid-flight write error = %v, want context.Canceled", err)
	}

	_, err := client.Read(context.Background(), "/cancelled-mid-flight.bin")
	var failure *FsError
	if !errors.As(err, &failure) || failure.Code != "not_found" {
		t.Fatalf("cancelled write left a visible revision: %v", err)
	}
	if _, err := client.Write(context.Background(), "/after-cancel.txt", []byte("ok"), WriteOptions{
		MimeType: "text/plain",
	}); err != nil {
		t.Fatalf("write after cancellation: %v", err)
	}
	readback, err := client.Read(context.Background(), "/after-cancel.txt")
	if err != nil || string(readback.Data) != "ok" {
		t.Fatalf("client unusable after cancellation: readback=%q err=%v", readback.Data, err)
	}
}

func TestCancellationWaitsForForeignCallSettlement(t *testing.T) {
	ctx, cancelContext := context.WithCancel(context.Background())
	resultChannel := make(chan operationResult[struct{}], 1)
	var cancelCalled atomic.Bool
	go func() {
		time.Sleep(50 * time.Millisecond)
		resultChannel <- operationResult[struct{}]{value: struct{}{}}
	}()
	cancelContext()
	started := time.Now()
	_, err := awaitOperation(ctx, resultChannel, func() { cancelCalled.Store(true) })
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled operation error = %v", err)
	}
	if !cancelCalled.Load() {
		t.Fatal("cancellation was not forwarded to the foreign call")
	}
	if elapsed := time.Since(started); elapsed < 40*time.Millisecond {
		t.Fatalf("operation returned before foreign settlement: %s", elapsed)
	}
}

func TestForeignPanicAbandonsOperationBeforeClose(t *testing.T) {
	client := openTestClient(t)
	_, err := runOperation(context.Background(), client, func(uint64) struct{} {
		panic("test-only generated call panic")
	})
	if !isCode(err, "internal") {
		t.Fatalf("foreign panic error = %v, want structured internal", err)
	}
	closed := make(chan error, 1)
	go func() {
		closed <- client.Close()
	}()
	select {
	case closeErr := <-closed:
		if closeErr != nil {
			t.Fatalf("close after foreign panic: %v", closeErr)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("close waited on an abandoned foreign operation")
	}
}

func TestConcurrentCloseIsIdempotent(t *testing.T) {
	client := openTestClient(t)
	const callers = 16
	errorsByCaller := make(chan error, callers)
	var wait sync.WaitGroup
	wait.Add(callers)
	for range callers {
		go func() {
			defer wait.Done()
			errorsByCaller <- client.Close()
		}()
	}
	wait.Wait()
	close(errorsByCaller)
	for err := range errorsByCaller {
		if err != nil {
			t.Fatalf("concurrent close: %v", err)
		}
	}
}

func TestConfigurationDiagnosticsRedactSecrets(t *testing.T) {
	database := DatabaseConfig{
		URL:      "postgres://user:database-secret@localhost/db",
		Schema:   "holtfs",
		PoolSize: 3,
	}
	s3 := S3Config{
		Endpoint:        "https://storage.invalid",
		Region:          "test",
		Bucket:          "bucket",
		AccessKeyID:     "access",
		SecretAccessKey: "storage-secret",
		PathStyle:       true,
	}
	secrets := [][]byte{
		[]byte("database-secret"),
		[]byte("access"),
		[]byte("storage-secret"),
	}
	for label, rendered := range map[string]string{
		"database": fmt.Sprintf("%#v", database),
		"s3":       fmt.Sprintf("%#v", s3),
	} {
		for _, secret := range secrets {
			if bytes.Contains([]byte(rendered), secret) {
				t.Fatalf("%s diagnostics leaked a credential: %s", label, rendered)
			}
		}
	}
}

func openTestClient(t *testing.T) *Client {
	t.Helper()
	fixture := loadSDKContractFixture(t)
	databasePath := filepath.ToSlash(filepath.Join(t.TempDir(), "holtfs.db"))
	client, err := Open(context.Background(), Config{
		Database: DatabaseConfig{
			URL:      "sqlite://" + databasePath + "?mode=rwc",
			PoolSize: 2,
		},
		Storage: StorageConfig{Kind: StorageMemory},
		Migrate: true,
	}, fixture.WorkspaceID, fixture.Actor)
	if err != nil {
		t.Fatalf("open client: %v", err)
	}
	return client
}

func loadSDKContractFixture(t *testing.T) sdkContractFixture {
	t.Helper()
	var data []byte
	var readError error
	for _, candidate := range []string{
		"../sdk-contract/fixture-v1.json",
		"sdk-contract/fixture-v1.json",
	} {
		data, readError = os.ReadFile(candidate)
		if readError == nil {
			break
		}
	}
	if readError != nil {
		t.Fatalf("read shared SDK contract fixture: %v", readError)
	}
	var fixture sdkContractFixture
	if err := json.Unmarshal(data, &fixture); err != nil {
		t.Fatalf("decode shared SDK contract fixture: %v", err)
	}
	if fixture.Version != 1 {
		t.Fatalf("SDK contract fixture version = %d, want 1", fixture.Version)
	}
	return fixture
}

// 0023 D-impl-9：oss 配置变体的 Go 编码（StorageConfig → bindings.FfiConfig）必须
// 落在 fixture 期望的逐键 FFI 投影上。
func TestOssConfigEncodingMatchesSharedFixture(t *testing.T) {
	fixture := loadSDKContractFixture(t)
	projection := fixture.OssFfiProjection
	if projection["storageKind"] != "oss" {
		t.Fatalf("fixture projection storageKind = %q, want oss", projection["storageKind"])
	}
	oss := fixture.OssConfig
	config := Config{
		Database: DatabaseConfig{URL: "sqlite::memory:"},
		Storage: StorageConfig{
			Kind: StorageOss,
			Oss: &OssConfig{
				Endpoint:               oss.Endpoint,
				PresignEndpoint:        oss.PresignEndpoint,
				Bucket:                 oss.Bucket,
				AccessKeyID:            oss.AccessKeyID,
				AccessKeySecret:        oss.AccessKeySecret,
				SecurityToken:          oss.SecurityToken,
				ManagedPrefix:          oss.ManagedPrefix,
				AddressingStyle:        oss.AddressingStyle,
				PresignAddressingStyle: oss.PresignAddressingStyle,
			},
		},
	}
	ffiConfig, err := config.bindingConfig()
	if err != nil {
		t.Fatalf("bindingConfig: %v", err)
	}
	assertPointerEqual := func(name string, got *string, want string) {
		t.Helper()
		if got == nil || *got != want {
			t.Fatalf("%s = %v, want %q", name, got, want)
		}
	}
	assertEqual := func(name, got, want string) {
		t.Helper()
		if got != want {
			t.Fatalf("%s = %q, want %q", name, got, want)
		}
	}
	assertEqual("StorageKind", ffiConfig.StorageKind, projection["storageKind"])
	assertPointerEqual("OssEndpoint", ffiConfig.OssEndpoint, projection["ossEndpoint"])
	assertPointerEqual("OssPresignEndpoint", ffiConfig.OssPresignEndpoint, projection["ossPresignEndpoint"])
	assertPointerEqual("OssBucket", ffiConfig.OssBucket, projection["ossBucket"])
	assertPointerEqual("OssAccessKeyId", ffiConfig.OssAccessKeyId, projection["ossAccessKeyId"])
	assertPointerEqual("OssAccessKeySecret", ffiConfig.OssAccessKeySecret, projection["ossAccessKeySecret"])
	assertPointerEqual("OssSecurityToken", ffiConfig.OssSecurityToken, projection["ossSecurityToken"])
	assertEqual("OssManagedPrefix", ffiConfig.OssManagedPrefix, projection["ossManagedPrefix"])
	assertEqual("OssAddressingStyle", ffiConfig.OssAddressingStyle, projection["ossAddressingStyle"])
	assertPointerEqual("OssPresignAddressingStyle", ffiConfig.OssPresignAddressingStyle, projection["ossPresignAddressingStyle"])
}

// P2 评审：省略 ManagedPrefix/AddressingStyle 时 Go 编码必须与显式默认逐键一致
// （零值不得直传 FFI——managed_prefix 空串会静默偏离文档默认 holtfs）。
func TestOssConfigDefaultFieldsFallBackToDocumentedDefaults(t *testing.T) {
	oss := OssConfig{
		Endpoint:        "https://oss-cn-fixture.aliyuncs.com",
		Bucket:          "fixture-bucket",
		AccessKeyID:     "fixture-access-key-id",
		AccessKeySecret: "fixture-access-key-secret",
	}
	withDefaults := Config{
		Database: DatabaseConfig{URL: "sqlite::memory:"},
		Storage:  StorageConfig{Kind: StorageOss, Oss: &oss},
	}
	explicit := withDefaults
	explicit.Storage.Oss.ManagedPrefix = defaultOssManagedPrefix
	explicit.Storage.Oss.AddressingStyle = defaultOssAddressingStyle

	omittedEncoded, err := withDefaults.bindingConfig()
	if err != nil {
		t.Fatalf("bindingConfig with omitted defaults: %v", err)
	}
	explicitEncoded, err := explicit.bindingConfig()
	if err != nil {
		t.Fatalf("bindingConfig with explicit defaults: %v", err)
	}
	if omittedEncoded.OssManagedPrefix != explicitEncoded.OssManagedPrefix ||
		omittedEncoded.OssAddressingStyle != explicitEncoded.OssAddressingStyle {
		t.Fatalf(
			"omitted defaults encode differently: prefix %q vs %q, style %q vs %q",
			omittedEncoded.OssManagedPrefix, explicitEncoded.OssManagedPrefix,
			omittedEncoded.OssAddressingStyle, explicitEncoded.OssAddressingStyle,
		)
	}
	if omittedEncoded.OssManagedPrefix != defaultOssManagedPrefix ||
		omittedEncoded.OssAddressingStyle != defaultOssAddressingStyle {
		t.Fatalf(
			"defaults did not fall back: prefix %q, style %q",
			omittedEncoded.OssManagedPrefix, omittedEncoded.OssAddressingStyle,
		)
	}
}
