package holtfspg

import (
	"context"
	"errors"
	"strconv"
	"strings"
	"sync"
	"time"
)

// ErrObjectNotFound can be returned by a storage adapter to signal a missing
// object. It is sanitized to a structured not_found error.
var ErrObjectNotFound = errors.New("object not found")

// notFoundReporter lets adapters mark their own not-found errors.
type notFoundReporter interface {
	NotFound() bool
}

// StorageBackend is the thin object store contract used for external
// (`content/…`) file content.
type StorageBackend interface {
	Capabilities() StorageCapabilities
	Put(ctx context.Context, locator ObjectLocator, data []byte, contentType string) error
	Get(ctx context.Context, locator ObjectLocator) ([]byte, error)
	Head(ctx context.Context, locator ObjectLocator) (StorageObject, error)
	Copy(ctx context.Context, source, destination ObjectLocator) error
	Delete(ctx context.Context, locator ObjectLocator) error
	List(ctx context.Context, prefix string) ([]StorageObject, error)
	PresignGet(ctx context.Context, locator ObjectLocator, ttlSec int64) (string, error)
	PresignPut(ctx context.Context, locator ObjectLocator, ttlSec int64, contentType string) (string, error)
}

// StoragePrefixOptions carries the physical prefix applied to managed keys.
type StoragePrefixOptions struct {
	ManagedPrefix string
}

func normalizePrefix(prefix string) string {
	if prefix == "" {
		return ""
	}
	return strings.TrimSuffix(prefix, "/")
}

func physicalManagedKey(prefix, logicalKey string) string {
	if prefix == "" {
		return logicalKey
	}
	return prefix + "/" + logicalKey
}

func mapStorageError(op string, cause error) error {
	if cause == nil {
		return nil
	}
	var existing *Error
	if errors.As(cause, &existing) {
		return existing
	}
	var reporter notFoundReporter
	if errors.Is(cause, ErrObjectNotFound) || (errors.As(cause, &reporter) && reporter.NotFound()) {
		return newError(
			"not_found",
			op+": object not found",
			stringPointer("the object may have been deleted; re-read the node"),
			nil,
			stringPointer("object"),
			false,
		)
	}
	return newError(
		"backend",
		op+": the object storage backend rejected the request",
		stringPointer("the failure is sanitized; retry, then inspect host logs if it persists"),
		nil,
		stringPointer("storage_backend"),
		true,
	)
}

func borrowedWriteRefusal(op string) *Error {
	return unsupportedError(
		"borrowed_content",
		op+" is not allowed on borrowed content; HoltFS owns managed objects only",
	)
}

// GuardStorageBackend enforces the 0015 §2.4 locator defense with no managed
// prefix.
func GuardStorageBackend(inner StorageBackend) StorageBackend {
	return GuardStorageBackendWithOptions(inner, StoragePrefixOptions{})
}

// GuardStorageBackendWithOptions enforces the locator defense and applies the
// managed prefix.
//
// The wrapped backend receives physical keys: managed locators gain the
// prefix, borrowed locators pass through untouched. Borrowed objects never
// accept writes, deletes, copy destinations or presigned PUTs; presigned PUT is
// limited to managed `staging/` keys.
func GuardStorageBackendWithOptions(inner StorageBackend, options StoragePrefixOptions) StorageBackend {
	prefix := normalizePrefix(options.ManagedPrefix)
	return &guardedStorage{inner: inner, prefix: prefix}
}

type guardedStorage struct {
	inner  StorageBackend
	prefix string
}

func (g *guardedStorage) toPhysical(locator ObjectLocator) (ObjectLocator, error) {
	validated, err := ValidateObjectLocator(locator)
	if err != nil {
		return ObjectLocator{}, err
	}
	if validated.Kind == LocatorKindManaged {
		return ManagedLocator(physicalManagedKey(g.prefix, validated.LogicalKey)), nil
	}
	return validated, nil
}

func (g *guardedStorage) toLogical(physical string) string {
	if g.prefix == "" {
		return physical
	}
	marker := g.prefix + "/"
	if strings.HasPrefix(physical, marker) {
		return physical[len(marker):]
	}
	return physical
}

func (g *guardedStorage) Capabilities() StorageCapabilities {
	return g.inner.Capabilities()
}

func (g *guardedStorage) Put(ctx context.Context, locator ObjectLocator, data []byte, contentType string) error {
	if locator.Kind == LocatorKindBorrowed {
		return borrowedWriteRefusal("put")
	}
	physical, err := g.toPhysical(locator)
	if err != nil {
		return err
	}
	return mapStorageError("put", g.inner.Put(ctx, physical, data, contentType))
}

func (g *guardedStorage) Get(ctx context.Context, locator ObjectLocator) ([]byte, error) {
	physical, err := g.toPhysical(locator)
	if err != nil {
		return nil, err
	}
	data, getErr := g.inner.Get(ctx, physical)
	return data, mapStorageError("get", getErr)
}

func (g *guardedStorage) Head(ctx context.Context, locator ObjectLocator) (StorageObject, error) {
	physical, err := g.toPhysical(locator)
	if err != nil {
		return StorageObject{}, err
	}
	object, headErr := g.inner.Head(ctx, physical)
	if headErr != nil {
		return StorageObject{}, mapStorageError("head", headErr)
	}
	object.Key = g.toLogical(object.Key)
	return object, nil
}

func (g *guardedStorage) Copy(ctx context.Context, source, destination ObjectLocator) error {
	if destination.Kind == LocatorKindBorrowed {
		return borrowedWriteRefusal("copy")
	}
	physicalSource, err := g.toPhysical(source)
	if err != nil {
		return err
	}
	physicalDestination, err := g.toPhysical(destination)
	if err != nil {
		return err
	}
	return mapStorageError("copy", g.inner.Copy(ctx, physicalSource, physicalDestination))
}

func (g *guardedStorage) Delete(ctx context.Context, locator ObjectLocator) error {
	if locator.Kind == LocatorKindBorrowed {
		return borrowedWriteRefusal("delete")
	}
	physical, err := g.toPhysical(locator)
	if err != nil {
		return err
	}
	return mapStorageError("delete", g.inner.Delete(ctx, physical))
}

func (g *guardedStorage) List(ctx context.Context, logicalPrefix string) ([]StorageObject, error) {
	if logicalPrefix != "" {
		if _, err := ValidateObjectKey(strings.TrimSuffix(logicalPrefix, "/"), "object_prefix"); err != nil {
			return nil, err
		}
	}
	physical := logicalPrefix
	if g.prefix != "" {
		physical = g.prefix + "/" + logicalPrefix
	}
	objects, err := g.inner.List(ctx, physical)
	if err != nil {
		return nil, mapStorageError("list", err)
	}
	for index := range objects {
		objects[index].Key = g.toLogical(objects[index].Key)
	}
	return objects, nil
}

func (g *guardedStorage) PresignGet(ctx context.Context, locator ObjectLocator, ttlSec int64) (string, error) {
	if !g.inner.Capabilities().PresignGet {
		return "", unsupportedError("presign_get", "this storage backend cannot presign GET requests")
	}
	physical, err := g.toPhysical(locator)
	if err != nil {
		return "", err
	}
	url, presignErr := g.inner.PresignGet(ctx, physical, ttlSec)
	return url, mapStorageError("presign_get", presignErr)
}

func (g *guardedStorage) PresignPut(ctx context.Context, locator ObjectLocator, ttlSec int64, contentType string) (string, error) {
	if !g.inner.Capabilities().PresignPut {
		return "", unsupportedError("presign_put", "this storage backend cannot presign PUT requests")
	}
	if locator.Kind != LocatorKindManaged || !strings.HasPrefix(locator.LogicalKey, "staging/") {
		return "", newError(
			"invalid_input",
			"presigned PUT is limited to managed `staging/` keys",
			stringPointer("request an upload through `RequestUpload`; do not presign content/ or borrowed keys"),
			nil,
			stringPointer("presign_put_scope"),
			false,
		)
	}
	physical, err := g.toPhysical(locator)
	if err != nil {
		return "", err
	}
	url, presignErr := g.inner.PresignPut(ctx, physical, ttlSec, contentType)
	return url, mapStorageError("presign_put", presignErr)
}

// ---------------------------------------------------------------------------
// In-memory backend
// ---------------------------------------------------------------------------

// MemoryStorageOptions configures the in-memory backend.
type MemoryStorageOptions struct {
	ManagedPrefix string
	Presign       bool
}

// MemoryStorage is a concurrency-safe in-memory managed backend with optional
// deterministic presign URLs.
//
// Methods enforce the same managed/borrowed defense as every native adapter.
// SeedBorrowed and SeedManaged bypass that defense so tests and local hosts can
// populate host-owned objects directly.
type MemoryStorage struct {
	mu      sync.RWMutex
	objects map[string]memoryObject
	prefix  string
	raw     *rawMemory
	view    StorageBackend
}

type memoryObject struct {
	data         []byte
	lastModified time.Time
}

type rawMemory struct {
	mu      *sync.RWMutex
	objects map[string]memoryObject
	presign bool
}

// NewMemoryStorage builds an in-memory backend.
func NewMemoryStorage(options MemoryStorageOptions) *MemoryStorage {
	storage := &MemoryStorage{
		objects: make(map[string]memoryObject),
		prefix:  normalizePrefix(options.ManagedPrefix),
	}
	storage.raw = &rawMemory{
		mu:      &storage.mu,
		objects: storage.objects,
		presign: options.Presign,
	}
	storage.view = GuardStorageBackendWithOptions(
		storage.raw,
		StoragePrefixOptions{ManagedPrefix: storage.prefix},
	)
	return storage
}

func (m *MemoryStorage) Capabilities() StorageCapabilities { return m.view.Capabilities() }

func (m *MemoryStorage) Put(ctx context.Context, locator ObjectLocator, data []byte, contentType string) error {
	return m.view.Put(ctx, locator, data, contentType)
}

func (m *MemoryStorage) Get(ctx context.Context, locator ObjectLocator) ([]byte, error) {
	return m.view.Get(ctx, locator)
}

func (m *MemoryStorage) Head(ctx context.Context, locator ObjectLocator) (StorageObject, error) {
	return m.view.Head(ctx, locator)
}

func (m *MemoryStorage) Copy(ctx context.Context, source, destination ObjectLocator) error {
	return m.view.Copy(ctx, source, destination)
}

func (m *MemoryStorage) Delete(ctx context.Context, locator ObjectLocator) error {
	return m.view.Delete(ctx, locator)
}

func (m *MemoryStorage) List(ctx context.Context, prefix string) ([]StorageObject, error) {
	return m.view.List(ctx, prefix)
}

func (m *MemoryStorage) PresignGet(ctx context.Context, locator ObjectLocator, ttlSec int64) (string, error) {
	return m.view.PresignGet(ctx, locator, ttlSec)
}

func (m *MemoryStorage) PresignPut(ctx context.Context, locator ObjectLocator, ttlSec int64, contentType string) (string, error) {
	return m.view.PresignPut(ctx, locator, ttlSec, contentType)
}

// SeedBorrowed stores a host-owned object without going through the write
// guard.
func (m *MemoryStorage) SeedBorrowed(objectKey string, data []byte, lastModified time.Time) error {
	if _, err := ValidateObjectKey(objectKey, "object_key"); err != nil {
		return err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	m.objects[objectKey] = memoryObject{data: append([]byte(nil), data...), lastModified: lastModified}
	return nil
}

// SeedManaged stores a managed object by logical key; the configured prefix is
// applied.
func (m *MemoryStorage) SeedManaged(logicalKey string, data []byte, lastModified time.Time) error {
	if _, err := ValidateObjectKey(logicalKey, "object_key"); err != nil {
		return err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	m.objects[physicalManagedKey(m.prefix, logicalKey)] = memoryObject{
		data:         append([]byte(nil), data...),
		lastModified: lastModified,
	}
	return nil
}

// SetObjectAgeForTest rewrites an object's last_modified timestamp for GC
// grace-period tests.
func (m *MemoryStorage) SetObjectAgeForTest(key string, lastModified time.Time) error {
	physical := key
	switch {
	case m.prefix == "":
	case strings.HasPrefix(key, m.prefix+"/"):
	default:
		physical = physicalManagedKey(m.prefix, key)
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	object, found := m.objects[physical]
	if !found {
		return mapStorageError("set_age", ErrObjectNotFound)
	}
	m.objects[physical] = memoryObject{data: object.data, lastModified: lastModified}
	return nil
}

func (r *rawMemory) Capabilities() StorageCapabilities {
	return StorageCapabilities{
		Get:        true,
		Put:        true,
		List:       true,
		PresignGet: r.presign,
		PresignPut: r.presign,
	}
}

func (r *rawMemory) Put(_ context.Context, locator ObjectLocator, data []byte, _ string) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.objects[rawKey(locator)] = memoryObject{data: append([]byte(nil), data...), lastModified: time.Now().UTC()}
	return nil
}

func (r *rawMemory) Get(_ context.Context, locator ObjectLocator) ([]byte, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	object, found := r.objects[rawKey(locator)]
	if !found {
		return nil, mapStorageError("get", ErrObjectNotFound)
	}
	return append([]byte(nil), object.data...), nil
}

func (r *rawMemory) Head(_ context.Context, locator ObjectLocator) (StorageObject, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	key := rawKey(locator)
	object, found := r.objects[key]
	if !found {
		return StorageObject{}, mapStorageError("head", ErrObjectNotFound)
	}
	return StorageObject{Key: key, SizeBytes: int64(len(object.data)), LastModified: object.lastModified}, nil
}

func (r *rawMemory) Copy(_ context.Context, source, destination ObjectLocator) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	object, found := r.objects[rawKey(source)]
	if !found {
		return mapStorageError("copy", ErrObjectNotFound)
	}
	r.objects[rawKey(destination)] = memoryObject{
		data:         append([]byte(nil), object.data...),
		lastModified: time.Now().UTC(),
	}
	return nil
}

func (r *rawMemory) Delete(_ context.Context, locator ObjectLocator) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.objects, rawKey(locator))
	return nil
}

func (r *rawMemory) List(_ context.Context, prefix string) ([]StorageObject, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	objects := make([]StorageObject, 0)
	for key, object := range r.objects {
		if strings.HasPrefix(key, prefix) {
			objects = append(objects, StorageObject{
				Key:          key,
				SizeBytes:    int64(len(object.data)),
				LastModified: object.lastModified,
			})
		}
	}
	return objects, nil
}

func (r *rawMemory) PresignGet(_ context.Context, locator ObjectLocator, ttlSec int64) (string, error) {
	if !r.presign {
		return "", unsupportedError("presign_get", "this storage backend cannot presign GET requests")
	}
	return "memory://" + rawKey(locator) + "?ttl=" + itoa(ttlSec), nil
}

func (r *rawMemory) PresignPut(_ context.Context, locator ObjectLocator, ttlSec int64, contentType string) (string, error) {
	if !r.presign {
		return "", unsupportedError("presign_put", "this storage backend cannot presign PUT requests")
	}
	return "memory://" + rawKey(locator) + "?ttl=" + itoa(ttlSec) + "&content-type=" + contentType, nil
}

func rawKey(locator ObjectLocator) string {
	if locator.Kind == LocatorKindManaged {
		return locator.LogicalKey
	}
	return locator.ObjectKey
}

func itoa(value int64) string {
	return strconv.FormatInt(value, 10)
}

// ---------------------------------------------------------------------------
// Amazon S3 / S3-compatible
// ---------------------------------------------------------------------------

// S3ListPage is one page of an S3 ListObjectsV2 response.
type S3ListPage struct {
	Objects               []StorageObject
	IsTruncated           bool
	NextContinuationToken string
}

// S3Client is the minimal structural surface of an S3-compatible client.
type S3Client interface {
	PutObject(ctx context.Context, bucket, key string, data []byte, contentType string) error
	GetObject(ctx context.Context, bucket, key string) ([]byte, error)
	HeadObject(ctx context.Context, bucket, key string) (StorageObject, error)
	CopyObject(ctx context.Context, bucket, sourceKey, destinationKey string) error
	DeleteObject(ctx context.Context, bucket, key string) error
	ListObjectsV2(ctx context.Context, bucket, prefix, continuationToken string) (S3ListPage, error)
}

// S3Presigner is the optional presign surface of an S3 client.
type S3Presigner interface {
	PresignGet(ctx context.Context, bucket, key string, ttlSec int64) (string, error)
	PresignPut(ctx context.Context, bucket, key string, ttlSec int64, contentType string) (string, error)
}

// S3StorageOptions configures the S3 adapter.
type S3StorageOptions struct {
	StoragePrefixOptions
	Bucket    string
	Presigner S3Presigner
}

// NewS3Storage wraps a structured S3 client with the managed/borrowed locator
// defense.
func NewS3Storage(client S3Client, options S3StorageOptions) StorageBackend {
	raw := &s3Storage{client: client, bucket: options.Bucket, presigner: options.Presigner}
	return GuardStorageBackendWithOptions(raw, options.StoragePrefixOptions)
}

type s3Storage struct {
	client    S3Client
	bucket    string
	presigner S3Presigner
}

func s3Key(locator ObjectLocator) string { return rawKey(locator) }

func (s *s3Storage) Capabilities() StorageCapabilities {
	return StorageCapabilities{
		Get:        true,
		Put:        true,
		List:       true,
		PresignGet: s.presigner != nil,
		PresignPut: s.presigner != nil,
	}
}

func (s *s3Storage) Put(ctx context.Context, locator ObjectLocator, data []byte, contentType string) error {
	return mapStorageError("put", s.client.PutObject(ctx, s.bucket, s3Key(locator), data, contentType))
}

func (s *s3Storage) Get(ctx context.Context, locator ObjectLocator) ([]byte, error) {
	data, err := s.client.GetObject(ctx, s.bucket, s3Key(locator))
	return data, mapStorageError("get", err)
}

func (s *s3Storage) Head(ctx context.Context, locator ObjectLocator) (StorageObject, error) {
	object, err := s.client.HeadObject(ctx, s.bucket, s3Key(locator))
	if err != nil {
		return StorageObject{}, mapStorageError("head", err)
	}
	object.Key = s3Key(locator)
	return object, nil
}

func (s *s3Storage) Copy(ctx context.Context, source, destination ObjectLocator) error {
	return mapStorageError(
		"copy",
		s.client.CopyObject(ctx, s.bucket, s3Key(source), s3Key(destination)),
	)
}

func (s *s3Storage) Delete(ctx context.Context, locator ObjectLocator) error {
	return mapStorageError("delete", s.client.DeleteObject(ctx, s.bucket, s3Key(locator)))
}

func (s *s3Storage) List(ctx context.Context, prefix string) ([]StorageObject, error) {
	objects := make([]StorageObject, 0)
	token := ""
	for {
		page, err := s.client.ListObjectsV2(ctx, s.bucket, prefix, token)
		if err != nil {
			return nil, mapStorageError("list", err)
		}
		objects = append(objects, page.Objects...)
		if !page.IsTruncated || page.NextContinuationToken == "" {
			break
		}
		token = page.NextContinuationToken
	}
	return objects, nil
}

func (s *s3Storage) PresignGet(ctx context.Context, locator ObjectLocator, ttlSec int64) (string, error) {
	if s.presigner == nil {
		return "", unsupportedError("presign_get", "this storage backend cannot presign GET requests")
	}
	url, err := s.presigner.PresignGet(ctx, s.bucket, s3Key(locator), ttlSec)
	return url, mapStorageError("presign_get", err)
}

func (s *s3Storage) PresignPut(ctx context.Context, locator ObjectLocator, ttlSec int64, contentType string) (string, error) {
	if s.presigner == nil {
		return "", unsupportedError("presign_put", "this storage backend cannot presign PUT requests")
	}
	url, err := s.presigner.PresignPut(ctx, s.bucket, s3Key(locator), ttlSec, contentType)
	return url, mapStorageError("presign_put", err)
}

// ---------------------------------------------------------------------------
// Alibaba Cloud OSS
// ---------------------------------------------------------------------------

// OSSListPage is one page of an OSS list response.
type OSSListPage struct {
	Objects     []StorageObject
	IsTruncated bool
	NextMarker  string
}

// OSSClient is the minimal structural surface of an OSS client.
type OSSClient interface {
	PutObject(ctx context.Context, name string, data []byte, contentType string) error
	GetObject(ctx context.Context, name string) ([]byte, error)
	HeadObject(ctx context.Context, name string) (StorageObject, error)
	CopyObject(ctx context.Context, name, sourceName string) error
	DeleteObject(ctx context.Context, name string) error
	ListObjects(ctx context.Context, prefix, marker string) (OSSListPage, error)
	SignatureURL(ctx context.Context, name string, ttlSec int64, method, contentType string) (string, error)
}

// NewOSSStorage wraps a structured OSS client with the locator defense.
func NewOSSStorage(client OSSClient, options StoragePrefixOptions) StorageBackend {
	return GuardStorageBackendWithOptions(&ossStorage{client: client}, options)
}

type ossStorage struct {
	client OSSClient
}

func (o *ossStorage) Capabilities() StorageCapabilities {
	return StorageCapabilities{Get: true, Put: true, List: true, PresignGet: true, PresignPut: true}
}

func (o *ossStorage) Put(ctx context.Context, locator ObjectLocator, data []byte, contentType string) error {
	return mapStorageError("put", o.client.PutObject(ctx, s3Key(locator), data, contentType))
}

func (o *ossStorage) Get(ctx context.Context, locator ObjectLocator) ([]byte, error) {
	data, err := o.client.GetObject(ctx, s3Key(locator))
	return data, mapStorageError("get", err)
}

func (o *ossStorage) Head(ctx context.Context, locator ObjectLocator) (StorageObject, error) {
	object, err := o.client.HeadObject(ctx, s3Key(locator))
	if err != nil {
		return StorageObject{}, mapStorageError("head", err)
	}
	object.Key = s3Key(locator)
	return object, nil
}

func (o *ossStorage) Copy(ctx context.Context, source, destination ObjectLocator) error {
	return mapStorageError("copy", o.client.CopyObject(ctx, s3Key(destination), s3Key(source)))
}

func (o *ossStorage) Delete(ctx context.Context, locator ObjectLocator) error {
	return mapStorageError("delete", o.client.DeleteObject(ctx, s3Key(locator)))
}

func (o *ossStorage) List(ctx context.Context, prefix string) ([]StorageObject, error) {
	objects := make([]StorageObject, 0)
	marker := ""
	for {
		page, err := o.client.ListObjects(ctx, prefix, marker)
		if err != nil {
			return nil, mapStorageError("list", err)
		}
		objects = append(objects, page.Objects...)
		if !page.IsTruncated || page.NextMarker == "" {
			break
		}
		marker = page.NextMarker
	}
	return objects, nil
}

func (o *ossStorage) PresignGet(ctx context.Context, locator ObjectLocator, ttlSec int64) (string, error) {
	url, err := o.client.SignatureURL(ctx, s3Key(locator), ttlSec, "GET", "")
	return url, mapStorageError("presign_get", err)
}

func (o *ossStorage) PresignPut(ctx context.Context, locator ObjectLocator, ttlSec int64, contentType string) (string, error) {
	url, err := o.client.SignatureURL(ctx, s3Key(locator), ttlSec, "PUT", contentType)
	return url, mapStorageError("presign_put", err)
}

// ---------------------------------------------------------------------------
// Supabase Storage
// ---------------------------------------------------------------------------

// SupabaseEntry is one entry returned by a bucket list call. A nil ID marks a
// pseudo-directory that must be walked recursively.
type SupabaseEntry struct {
	Name      string
	ID        *string
	Size      int64
	UpdatedAt *time.Time
}

// SupabaseBucketClient is the minimal structural surface of a bucket client.
type SupabaseBucketClient interface {
	Upload(ctx context.Context, path string, data []byte, contentType string) error
	Download(ctx context.Context, path string) ([]byte, error)
	List(ctx context.Context, path, search string, limit int) ([]SupabaseEntry, error)
	Copy(ctx context.Context, from, to string) error
	Remove(ctx context.Context, paths []string) error
}

// SupabasePresigner is the optional signed-URL surface.
type SupabasePresigner interface {
	CreateSignedURL(ctx context.Context, path string, ttlSec int64) (string, error)
	CreateSignedUploadURL(ctx context.Context, path string) (string, error)
}

// SupabaseStorageOptions configures the Supabase adapter.
type SupabaseStorageOptions struct {
	StoragePrefixOptions
	Presigner SupabasePresigner
}

// NewSupabaseStorage wraps a Supabase bucket client with the locator defense.
func NewSupabaseStorage(client SupabaseBucketClient, options SupabaseStorageOptions) StorageBackend {
	return GuardStorageBackendWithOptions(
		&supabaseStorage{client: client, presigner: options.Presigner},
		options.StoragePrefixOptions,
	)
}

type supabaseStorage struct {
	client    SupabaseBucketClient
	presigner SupabasePresigner
}

func (s *supabaseStorage) Capabilities() StorageCapabilities {
	return StorageCapabilities{
		Get:        true,
		Put:        true,
		List:       true,
		PresignGet: s.presigner != nil,
		PresignPut: s.presigner != nil,
	}
}

func (s *supabaseStorage) Put(ctx context.Context, locator ObjectLocator, data []byte, contentType string) error {
	return mapStorageError("put", s.client.Upload(ctx, s3Key(locator), data, contentType))
}

func (s *supabaseStorage) Get(ctx context.Context, locator ObjectLocator) ([]byte, error) {
	data, err := s.client.Download(ctx, s3Key(locator))
	return data, mapStorageError("get", err)
}

func (s *supabaseStorage) Head(ctx context.Context, locator ObjectLocator) (StorageObject, error) {
	key := s3Key(locator)
	directory, name := supabaseDirName(key), supabaseFileName(key)
	entries, err := s.client.List(ctx, directory, name, 100)
	if err != nil {
		return StorageObject{}, mapStorageError("head", err)
	}
	for _, entry := range entries {
		if entry.Name == name {
			object := StorageObject{Key: key, SizeBytes: entry.Size}
			if entry.UpdatedAt != nil {
				object.LastModified = *entry.UpdatedAt
			}
			return object, nil
		}
	}
	return StorageObject{}, mapStorageError("head", ErrObjectNotFound)
}

func (s *supabaseStorage) Copy(ctx context.Context, source, destination ObjectLocator) error {
	return mapStorageError("copy", s.client.Copy(ctx, s3Key(source), s3Key(destination)))
}

func (s *supabaseStorage) Delete(ctx context.Context, locator ObjectLocator) error {
	return mapStorageError("delete", s.client.Remove(ctx, []string{s3Key(locator)}))
}

func (s *supabaseStorage) List(ctx context.Context, prefix string) ([]StorageObject, error) {
	objects := make([]StorageObject, 0)
	var walk func(path string, depth int) error
	walk = func(path string, depth int) error {
		if depth > 32 {
			return mapStorageError("list", errors.New("supabase folder depth exceeded"))
		}
		entries, err := s.client.List(ctx, path, "", 1000)
		if err != nil {
			return mapStorageError("list", err)
		}
		for _, entry := range entries {
			key := path + entry.Name
			if entry.ID == nil {
				if err := walk(key+"/", depth+1); err != nil {
					return err
				}
				continue
			}
			object := StorageObject{Key: key, SizeBytes: entry.Size}
			if entry.UpdatedAt != nil {
				object.LastModified = *entry.UpdatedAt
			}
			objects = append(objects, object)
		}
		return nil
	}
	if err := walk(prefix, 0); err != nil {
		return nil, err
	}
	return objects, nil
}

func (s *supabaseStorage) PresignGet(ctx context.Context, locator ObjectLocator, ttlSec int64) (string, error) {
	if s.presigner == nil {
		return "", unsupportedError("presign_get", "this storage backend cannot presign GET requests")
	}
	url, err := s.presigner.CreateSignedURL(ctx, s3Key(locator), ttlSec)
	return url, mapStorageError("presign_get", err)
}

func (s *supabaseStorage) PresignPut(ctx context.Context, locator ObjectLocator, _ int64, _ string) (string, error) {
	if s.presigner == nil {
		return "", unsupportedError("presign_put", "this storage backend cannot presign PUT requests")
	}
	url, err := s.presigner.CreateSignedUploadURL(ctx, s3Key(locator))
	return url, mapStorageError("presign_put", err)
}

func supabaseDirName(key string) string {
	index := strings.LastIndex(key, "/")
	if index < 0 {
		return ""
	}
	return key[:index]
}

func supabaseFileName(key string) string {
	index := strings.LastIndex(key, "/")
	if index < 0 {
		return key
	}
	return key[index+1:]
}

var (
	_ StorageBackend = (*MemoryStorage)(nil)
	_ StorageBackend = (*guardedStorage)(nil)
)
