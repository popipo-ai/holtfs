//go:build contract

package holtfs

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"
)

// TestBoundLayoutContract exercises the bound layout end to end on real
// PostgreSQL: the compose bound-fixture service provisions the legacy tables
// (examples/legacy-adoption SQL), and the client opens with Migrate=true —
// facade provisions the managed schema and claims the layout fingerprint
// (schema contract v4), then the fail-closed gates evaluate the manifest
// privileges granted to holtfs_runtime.
func TestBoundLayoutContract(t *testing.T) {
	databaseURL := requiredEnvironment(t, "HOLTFS_TEST_DATABASE_URL")
	runtimeURL := strings.Replace(databaseURL, "postgres:postgres", "holtfs_runtime:holtfs-runtime", 1)

	layout := boundLayoutFixture()
	client, err := Open(context.Background(), Config{
		Database: DatabaseConfig{
			URL:      runtimeURL,
			Schema:   "holtfs",
			PoolSize: 4,
			Layout:   &layout,
		},
		Storage: StorageConfig{Kind: StorageMemory},
		Migrate: true,
	}, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "agent:go/bound-contract")
	if err != nil {
		t.Fatalf("open with bound layout: %v", err)
	}
	t.Cleanup(func() {
		if closeErr := client.Close(); closeErr != nil {
			t.Errorf("close bound client: %v", closeErr)
		}
	})

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	// Legacy rows are visible through the bound mapping (parent_file_id IS NULL →
	// they surface at the workspace root by basename).
	listed, err := client.Exec(ctx, "ls -- /")
	if err != nil {
		t.Fatalf("ls workspace root via bound layout: %v", err)
	}
	rootListing := string(listed.Stdout)
	if !strings.Contains(rootListing, "cover.png") || !strings.Contains(rootListing, "summary.md") {
		t.Fatalf("legacy rows not visible via bound layout: %q", rootListing)
	}

	// Representative mutation flow on bound tables.
	flow, err := client.Exec(ctx,
		"mkdir -p -- /docs && echo bound-contract > /docs/a.txt && mv -- /docs/a.txt /docs/b.txt && cat -- /docs/b.txt")
	if err != nil {
		t.Fatalf("mutation flow on bound layout: %v", err)
	}
	if !strings.Contains(string(flow.Stdout), "bound-contract") {
		t.Fatalf("read-back mismatch on bound layout: %q", flow.Stdout)
	}

	// Fingerprint mismatch: a different layout against the same claimed database
	// must fail with layout_contract_violation (split-brain guard).
	wrongLayout := boundLayoutFixture()
	wrongLayout.FileGraph.Nodes.Columns.Name = "display_name"
	mismatchClient, err := Open(context.Background(), Config{
		Database: DatabaseConfig{
			URL:      runtimeURL,
			Schema:   "holtfs",
			PoolSize: 2,
			Layout:   &wrongLayout,
		},
		Storage: StorageConfig{Kind: StorageMemory},
	}, randomUUID(t), "agent:go/bound-mismatch")
	if err == nil {
		_ = mismatchClient.Close()
		t.Fatal("expected layout fingerprint mismatch to reject open")
	}
	var fsError *FsError
	if !errors.As(err, &fsError) {
		t.Fatalf("expected structured FsError, got %T: %v", err, err)
	}
	if fsError.Code != "layout_contract_violation" {
		t.Fatalf("expected layout_contract_violation, got %q: %v", fsError.Code, err)
	}
}
