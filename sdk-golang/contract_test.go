//go:build contract && linux && amd64 && cgo

package holtfs

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"strings"
	"testing"
	"time"
)

const externalPayload = "HoltFS Go SDK external PostgreSQL 17 and S3 contract payload\n"
const borrowedPayload = "borrowed object fixture\n"
const orphanObjectKey = "content/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

func TestExternalPostgresAndS3Contract(t *testing.T) {
	databaseURL := requiredEnvironment(t, "HOLTFS_TEST_DATABASE_URL")
	s3Endpoint := requiredEnvironment(t, "HOLTFS_TEST_S3_ENDPOINT")
	s3Region := requiredEnvironment(t, "HOLTFS_TEST_S3_REGION")
	s3Bucket := requiredEnvironment(t, "HOLTFS_TEST_S3_BUCKET")
	s3AccessKeyID := requiredEnvironment(t, "HOLTFS_TEST_S3_ACCESS_KEY_ID")
	s3SecretAccessKey := requiredEnvironment(t, "HOLTFS_TEST_S3_SECRET_ACCESS_KEY")
	unique := randomHex(t, 10)

	client, err := Open(context.Background(), Config{
		Database: DatabaseConfig{
			URL:      databaseURL,
			Schema:   "holtfs_sdk_go_" + unique,
			PoolSize: 4,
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
				Prefix:          "",
			},
		},
		InlineThreshold: 8,
		Migrate:         true,
	}, randomUUID(t), "agent:go/external-contract")
	if err != nil {
		t.Fatalf("open PostgreSQL + S3 client: %v", err)
	}
	t.Cleanup(func() {
		if closeErr := client.Close(); closeErr != nil {
			t.Errorf("close external client: %v", closeErr)
		}
	})

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	if _, err := client.Mkdir(ctx, "/external", true); err != nil {
		t.Fatalf("mkdir external directory: %v", err)
	}
	payload := []byte(externalPayload)
	if _, err := client.Write(ctx, "/external/payload.txt", payload, WriteOptions{
		MimeType:       "text/plain; charset=utf-8",
		IdempotencyKey: "go-external-write-" + unique,
	}); err != nil {
		t.Fatalf("write external content: %v", err)
	}
	content, err := client.Read(ctx, "/external/payload.txt")
	if err != nil {
		t.Fatalf("read external content: %v", err)
	}
	if content.Inline || !bytes.Equal(content.Data, payload) {
		t.Fatalf("external read = inline %t data %q", content.Inline, content.Data)
	}

	result, err := client.Exec(ctx, "url --ttl 60 -- /external/payload.txt")
	if err != nil {
		t.Fatalf("presign external content: %v", err)
	}
	if result.Status != 0 || result.Stderr != "" {
		t.Fatalf("presign shell result = status %d stderr %q", result.Status, result.Stderr)
	}
	url := strings.TrimSpace(string(result.Stdout))
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
	if err != nil {
		t.Fatalf("construct presigned GET: %v", err)
	}
	response, err := http.DefaultClient.Do(request)
	if err != nil {
		t.Fatalf("perform presigned GET: %v", err)
	}
	defer func() {
		if closeErr := response.Body.Close(); closeErr != nil {
			t.Errorf("close presigned response: %v", closeErr)
		}
	}()
	responseBody, err := io.ReadAll(io.LimitReader(response.Body, 1<<20))
	if err != nil {
		t.Fatalf("read presigned response: %v", err)
	}
	if response.StatusCode != http.StatusOK || !bytes.Equal(responseBody, payload) {
		t.Fatalf("presigned GET = status %d body %q", response.StatusCode, responseBody)
	}

	uploadPayload := []byte("browser upload through the public Go SDK\n")
	uploadDigest := sha256.Sum256(uploadPayload)
	ticket, err := client.RequestUpload(ctx, "/external/upload.txt", UploadOptions{
		ExpectedSHA256: hex.EncodeToString(uploadDigest[:]),
		ExpectedSize:   uint64(len(uploadPayload)),
		MimeType:       "text/plain",
		TTL:            time.Minute,
		Write:          WriteOptions{IdempotencyKey: "go-external-upload-" + unique},
	})
	if err != nil {
		t.Fatalf("request browser upload: %v", err)
	}
	putRequest, err := http.NewRequestWithContext(
		ctx,
		http.MethodPut,
		ticket.URL,
		bytes.NewReader(uploadPayload),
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
	uploaded, err := client.FinalizeUpload(ctx, ticket.UploadID)
	if err != nil || uploaded.CurrentRevisionID == nil {
		t.Fatalf("finalize upload = %#v, %v", uploaded, err)
	}
	uploadedContent, err := client.Read(ctx, "/external/upload.txt")
	if err != nil || !bytes.Equal(uploadedContent.Data, uploadPayload) {
		t.Fatalf("read finalized upload = %#v, %v", uploadedContent, err)
	}

	adopted, err := client.Adopt(
		ctx,
		"/external/borrowed.txt",
		"borrowed/fixture.txt",
		VerifyAdopt(),
		WriteOptions{MimeType: "text/plain", IdempotencyKey: "go-adopt-" + unique},
	)
	if err != nil || adopted.CurrentRevisionID == nil {
		t.Fatalf("adopt borrowed object = %#v, %v", adopted, err)
	}
	adoptedStat, err := client.Stat(ctx, "/external/borrowed.txt")
	if err != nil || adoptedStat.ContentOwnership == nil || *adoptedStat.ContentOwnership != OwnershipBorrowed {
		t.Fatalf("adopted stat = %#v, %v", adoptedStat, err)
	}
	adoptedContent, err := client.Read(ctx, "/external/borrowed.txt")
	if err != nil || string(adoptedContent.Data) != borrowedPayload {
		t.Fatalf("read adopted content = %#v, %v", adoptedContent, err)
	}

	dryRun, err := client.GCOrphans(ctx, GcOptions{
		GracePeriod: time.Nanosecond,
		BatchSize:   16,
		DryRun:      true,
	})
	if err != nil || !containsString(dryRun.WouldDeleteKeys, orphanObjectKey) {
		t.Fatalf("GC dry run = %#v, %v", dryRun, err)
	}
	collected, err := client.GCOrphans(ctx, GcOptions{
		GracePeriod: time.Nanosecond,
		BatchSize:   16,
		DryRun:      false,
	})
	if err != nil || !containsString(collected.DeletedKeys, orphanObjectKey) {
		t.Fatalf("GC execute = %#v, %v", collected, err)
	}

	_, err = client.Read(ctx, "/external/missing.txt")
	var failure *FsError
	if !errors.As(err, &failure) || failure.Code != "not_found" || failure.Path == nil {
		t.Fatalf("external structured error = %#v", err)
	}
	if *failure.Path != "/external/missing.txt" || failure.Retryable {
		t.Fatalf("external structured fields = %#v", failure)
	}
}

func containsString(values []string, expected string) bool {
	for _, value := range values {
		if value == expected {
			return true
		}
	}
	return false
}

func requiredEnvironment(t *testing.T, name string) string {
	t.Helper()
	value, present := os.LookupEnv(name)
	if !present || value == "" {
		t.Fatalf("required contract environment %s is empty", name)
	}
	return value
}

func randomHex(t *testing.T, byteCount int) string {
	t.Helper()
	value := make([]byte, byteCount)
	if _, err := rand.Read(value); err != nil {
		t.Fatalf("generate random contract identifier: %v", err)
	}
	return hex.EncodeToString(value)
}

func randomUUID(t *testing.T) string {
	t.Helper()
	value := make([]byte, 16)
	if _, err := rand.Read(value); err != nil {
		t.Fatalf("generate workspace UUID: %v", err)
	}
	value[6] = (value[6] & 0x0f) | 0x40
	value[8] = (value[8] & 0x3f) | 0x80
	encoded := hex.EncodeToString(value)
	return fmt.Sprintf(
		"%s-%s-%s-%s-%s",
		encoded[0:8],
		encoded[8:12],
		encoded[12:16],
		encoded[16:20],
		encoded[20:32],
	)
}
