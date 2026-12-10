package holtfspg

import (
	"context"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestMemoryStorageGuardAndPresign(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	storage := NewMemoryStorage(MemoryStorageOptions{ManagedPrefix: "tenant", Presign: true})
	if !storage.Capabilities().PresignPut || !storage.Capabilities().PresignGet {
		t.Fatal("expected presign capabilities")
	}
	if err := storage.Put(ctx, ManagedLocator("content/a"), []byte("hello"), "text/plain"); err != nil {
		t.Fatalf("put: %v", err)
	}
	data, err := storage.Get(ctx, ManagedLocator("content/a"))
	if err != nil || string(data) != "hello" {
		t.Fatalf("get: %v %q", err, data)
	}
	head, err := storage.Head(ctx, ManagedLocator("content/a"))
	if err != nil {
		t.Fatalf("head: %v", err)
	}
	if head.Key != "content/a" || head.SizeBytes != 5 {
		t.Fatalf("unexpected head %+v", head)
	}
	objects, err := storage.List(ctx, "content/")
	if err != nil {
		t.Fatalf("list: %v", err)
	}
	if len(objects) != 1 || objects[0].Key != "content/a" {
		t.Fatalf("unexpected list %+v", objects)
	}

	if err := storage.SeedBorrowed("host/a", []byte("borrowed"), time.Now()); err != nil {
		t.Fatalf("seed borrowed: %v", err)
	}
	if data, err := storage.Get(ctx, BorrowedLocator("host/a")); err != nil || string(data) != "borrowed" {
		t.Fatalf("read borrowed: %v %q", err, data)
	}
	if err := storage.Put(ctx, BorrowedLocator("host/a"), []byte("x"), "text/plain"); !isCode(err, "unsupported") {
		t.Fatalf("borrowed put must be refused, got %v", err)
	}
	if err := storage.Delete(ctx, BorrowedLocator("host/a")); !isCode(err, "unsupported") {
		t.Fatalf("borrowed delete must be refused, got %v", err)
	}
	if err := storage.Copy(ctx, ManagedLocator("content/a"), BorrowedLocator("host/b")); !isCode(err, "unsupported") {
		t.Fatalf("borrowed copy destination must be refused, got %v", err)
	}
	if _, err := storage.PresignPut(ctx, BorrowedLocator("host/a"), 60, "text/plain"); !isCode(err, "invalid_input") {
		t.Fatalf("borrowed presign put must be refused, got %v", err)
	}
	if _, err := storage.PresignPut(ctx, ManagedLocator("content/a"), 60, "text/plain"); !isCode(err, "invalid_input") {
		t.Fatalf("presign put outside staging must be refused, got %v", err)
	}
	url, err := storage.PresignPut(ctx, ManagedLocator("staging/u"), 60, "text/plain")
	if err != nil || !strings.Contains(url, "tenant/staging/u") {
		t.Fatalf("presign put: %q %v", url, err)
	}
	if err := storage.Delete(ctx, ManagedLocator("content/a")); err != nil {
		t.Fatalf("delete managed: %v", err)
	}
	if _, err := storage.Get(ctx, ManagedLocator("content/a")); !isCode(err, "not_found") {
		t.Fatalf("expected not_found, got %v", err)
	}
}

func TestMemoryStorageSetObjectAge(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	storage := NewMemoryStorage(MemoryStorageOptions{ManagedPrefix: "p"})
	if err := storage.Put(ctx, ManagedLocator("content/x"), []byte("x"), "text/plain"); err != nil {
		t.Fatalf("put: %v", err)
	}
	old := time.Unix(0, 0).UTC()
	if err := storage.SetObjectAgeForTest("content/x", old); err != nil {
		t.Fatalf("set age logical: %v", err)
	}
	head, err := storage.Head(ctx, ManagedLocator("content/x"))
	if err != nil {
		t.Fatalf("head: %v", err)
	}
	if !head.LastModified.Equal(old) {
		t.Fatalf("expected logical age rewrite, got %v", head.LastModified)
	}
	if err := storage.SetObjectAgeForTest("p/content/x", old.Add(time.Hour)); err != nil {
		t.Fatalf("set age physical: %v", err)
	}
}

type fakeS3 struct {
	mu       sync.Mutex
	objects  map[string][]byte
	lastGet  string
	lastPut  string
	lastCopy [2]string
	listPage []StorageObject
}

func (f *fakeS3) PutObject(_ context.Context, _ string, key string, data []byte, _ string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.objects[key] = append([]byte(nil), data...)
	f.lastPut = key
	return nil
}

func (f *fakeS3) GetObject(_ context.Context, _ string, key string) ([]byte, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.lastGet = key
	data, ok := f.objects[key]
	if !ok {
		return nil, ErrObjectNotFound
	}
	return data, nil
}

func (f *fakeS3) HeadObject(_ context.Context, _ string, key string) (StorageObject, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	data, ok := f.objects[key]
	if !ok {
		return StorageObject{}, ErrObjectNotFound
	}
	return StorageObject{Key: key, SizeBytes: int64(len(data)), LastModified: time.Now()}, nil
}

func (f *fakeS3) CopyObject(_ context.Context, _ string, sourceKey, destinationKey string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.lastCopy = [2]string{sourceKey, destinationKey}
	data, ok := f.objects[sourceKey]
	if !ok {
		return ErrObjectNotFound
	}
	f.objects[destinationKey] = append([]byte(nil), data...)
	return nil
}

func (f *fakeS3) DeleteObject(_ context.Context, _ string, key string) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	delete(f.objects, key)
	return nil
}

func (f *fakeS3) ListObjectsV2(_ context.Context, _ string, prefix, _ string) (S3ListPage, error) {
	return S3ListPage{Objects: f.listPage}, nil
}

type fakeS3Presigner struct {
	getKey string
	putKey string
}

func (f *fakeS3Presigner) PresignGet(_ context.Context, _, key string, _ int64) (string, error) {
	f.getKey = key
	return "https://s3.example/" + key, nil
}

func (f *fakeS3Presigner) PresignPut(_ context.Context, _, key string, _ int64, _ string) (string, error) {
	f.putKey = key
	return "https://s3.example/put/" + key, nil
}

func TestS3StorageAppliesManagedPrefixOnly(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	client := &fakeS3{objects: map[string][]byte{}}
	presigner := &fakeS3Presigner{}
	storage := NewS3Storage(client, S3StorageOptions{
		StoragePrefixOptions: StoragePrefixOptions{ManagedPrefix: "pfx"},
		Bucket:               "bucket",
		Presigner:            presigner,
	})
	if err := storage.Put(ctx, ManagedLocator("content/a"), []byte("a"), "text/plain"); err != nil {
		t.Fatalf("put: %v", err)
	}
	if client.lastPut != "pfx/content/a" {
		t.Fatalf("managed prefix was not applied: %q", client.lastPut)
	}
	client.objects["host/a"] = []byte("borrowed")
	data, err := storage.Get(ctx, BorrowedLocator("host/a"))
	if err != nil || string(data) != "borrowed" {
		t.Fatalf("borrowed get: %v %q", err, data)
	}
	if client.lastGet != "host/a" {
		t.Fatalf("borrowed key must pass through untouched: %q", client.lastGet)
	}
	if _, err := storage.PresignGet(ctx, BorrowedLocator("host/a"), 60); err != nil {
		t.Fatalf("borrowed presign get: %v", err)
	}
	if presigner.getKey != "host/a" {
		t.Fatalf("expected borrowed presign key, got %q", presigner.getKey)
	}
	if err := storage.Copy(ctx, ManagedLocator("content/a"), ManagedLocator("content/b")); err != nil {
		t.Fatalf("copy: %v", err)
	}
	if client.lastCopy != [2]string{"pfx/content/a", "pfx/content/b"} {
		t.Fatalf("unexpected physical copy pair %v", client.lastCopy)
	}
	if _, err := storage.PresignPut(ctx, ManagedLocator("staging/u"), 60, "text/plain"); err != nil {
		t.Fatalf("presign put: %v", err)
	}
	if presigner.putKey != "pfx/staging/u" {
		t.Fatalf("unexpected presign put key %q", presigner.putKey)
	}
	client.listPage = []StorageObject{{Key: "pfx/content/a", SizeBytes: 1}}
	objects, err := storage.List(ctx, "content/")
	if err != nil {
		t.Fatalf("list: %v", err)
	}
	if len(objects) != 1 || objects[0].Key != "content/a" {
		t.Fatalf("list did not strip the managed prefix: %+v", objects)
	}
}

type fakeOSS struct {
	objects   map[string][]byte
	signCalls []string
}

func (f *fakeOSS) PutObject(_ context.Context, name string, data []byte, _ string) error {
	f.objects[name] = append([]byte(nil), data...)
	return nil
}

func (f *fakeOSS) GetObject(_ context.Context, name string) ([]byte, error) {
	data, ok := f.objects[name]
	if !ok {
		return nil, ErrObjectNotFound
	}
	return data, nil
}

func (f *fakeOSS) HeadObject(_ context.Context, name string) (StorageObject, error) {
	data, ok := f.objects[name]
	if !ok {
		return StorageObject{}, ErrObjectNotFound
	}
	return StorageObject{Key: name, SizeBytes: int64(len(data)), LastModified: time.Now()}, nil
}

func (f *fakeOSS) CopyObject(_ context.Context, name, sourceName string) error {
	data, ok := f.objects[sourceName]
	if !ok {
		return ErrObjectNotFound
	}
	f.objects[name] = append([]byte(nil), data...)
	return nil
}

func (f *fakeOSS) DeleteObject(_ context.Context, name string) error {
	delete(f.objects, name)
	return nil
}

func (f *fakeOSS) ListObjects(_ context.Context, prefix, _ string) (OSSListPage, error) {
	objects := make([]StorageObject, 0)
	for key, data := range f.objects {
		if strings.HasPrefix(key, prefix) {
			objects = append(objects, StorageObject{Key: key, SizeBytes: int64(len(data)), LastModified: time.Now()})
		}
	}
	return OSSListPage{Objects: objects}, nil
}

func (f *fakeOSS) SignatureURL(_ context.Context, name string, _ int64, method, contentType string) (string, error) {
	f.signCalls = append(f.signCalls, method+":"+name+":"+contentType)
	return "https://oss.example/" + name, nil
}

func TestOSSStoragePrefixAndSignature(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	client := &fakeOSS{objects: map[string][]byte{}}
	storage := NewOSSStorage(client, StoragePrefixOptions{ManagedPrefix: "pfx"})
	if err := storage.Put(ctx, ManagedLocator("content/a"), []byte("a"), "text/plain"); err != nil {
		t.Fatalf("put: %v", err)
	}
	if _, ok := client.objects["pfx/content/a"]; !ok {
		t.Fatal("managed prefix was not applied")
	}
	if _, err := storage.PresignPut(ctx, ManagedLocator("staging/u"), 60, "text/plain"); err != nil {
		t.Fatalf("presign put: %v", err)
	}
	if _, err := storage.PresignGet(ctx, ManagedLocator("content/a"), 60); err != nil {
		t.Fatalf("presign get: %v", err)
	}
	if len(client.signCalls) != 2 ||
		client.signCalls[0] != "PUT:pfx/staging/u:text/plain" ||
		client.signCalls[1] != "GET:pfx/content/a:" {
		t.Fatalf("unexpected signature calls %v", client.signCalls)
	}
}

type fakeSupabase struct {
	objects map[string][]byte
	entries map[string][]SupabaseEntry
}

func (f *fakeSupabase) Upload(_ context.Context, path string, data []byte, _ string) error {
	f.objects[path] = append([]byte(nil), data...)
	return nil
}

func (f *fakeSupabase) Download(_ context.Context, path string) ([]byte, error) {
	data, ok := f.objects[path]
	if !ok {
		return nil, ErrObjectNotFound
	}
	return data, nil
}

func (f *fakeSupabase) List(_ context.Context, path, search string, _ int) ([]SupabaseEntry, error) {
	entries := f.entries[path]
	if search == "" {
		return entries, nil
	}
	filtered := make([]SupabaseEntry, 0)
	for _, entry := range entries {
		if entry.Name == search {
			filtered = append(filtered, entry)
		}
	}
	return filtered, nil
}

func (f *fakeSupabase) Copy(_ context.Context, from, to string) error {
	data, ok := f.objects[from]
	if !ok {
		return ErrObjectNotFound
	}
	f.objects[to] = append([]byte(nil), data...)
	return nil
}

func (f *fakeSupabase) Remove(_ context.Context, paths []string) error {
	for _, path := range paths {
		delete(f.objects, path)
	}
	return nil
}

func TestSupabaseStorageRecursiveListAndHead(t *testing.T) {
	t.Parallel()
	ctx := context.Background()
	fileID := "file-id"
	client := &fakeSupabase{
		objects: map[string][]byte{"pfx/content/abc": []byte("abc")},
		entries: map[string][]SupabaseEntry{
			"pfx/content/": {
				{Name: "abc", ID: &fileID, Size: 3},
			},
			"pfx/content": {
				{Name: "abc", ID: &fileID, Size: 3},
			},
		},
	}
	storage := NewSupabaseStorage(client, SupabaseStorageOptions{
		StoragePrefixOptions: StoragePrefixOptions{ManagedPrefix: "pfx"},
	})
	objects, err := storage.List(ctx, "content/")
	if err != nil {
		t.Fatalf("list: %v", err)
	}
	if len(objects) != 1 || objects[0].Key != "content/abc" {
		t.Fatalf("unexpected recursive listing %+v", objects)
	}
	head, err := storage.Head(ctx, ManagedLocator("content/abc"))
	if err != nil {
		t.Fatalf("head: %v", err)
	}
	if head.Key != "content/abc" || head.SizeBytes != 3 {
		t.Fatalf("unexpected head %+v", head)
	}
	if _, err := storage.PresignGet(ctx, ManagedLocator("content/abc"), 60); !isCode(err, "unsupported") {
		t.Fatalf("expected unsupported presign, got %v", err)
	}
}

func TestValidateObjectLocator(t *testing.T) {
	t.Parallel()
	if _, err := ValidateObjectLocator(ManagedLocator("/bad")); !isCode(err, "invalid_path") {
		t.Fatalf("expected invalid managed key, got %v", err)
	}
	if _, err := ValidateObjectLocator(BorrowedLocator("a/../b")); !isCode(err, "invalid_path") {
		t.Fatalf("expected invalid borrowed key, got %v", err)
	}
	if _, err := ValidateObjectLocator(ObjectLocator{Kind: "weird"}); !isCode(err, "invalid_input") {
		t.Fatalf("expected invalid locator kind, got %v", err)
	}
}

func isCode(err error, code string) bool {
	if err == nil {
		return false
	}
	fsErr, ok := AsError(err)
	return ok && fsErr.Code == code
}
