//go:build linux && amd64 && cgo

package holtfs

import (
	"fmt"
	"math"
	"time"

	bindings "github.com/popipo-ai/holtfs/sdk-golang/internal/bindings"
)

const (
	defaultSchema          = "holtfs"
	defaultDatabasePool    = uint32(10)
	defaultInlineThreshold = uint64(64 * 1024)
	defaultMaxFileSize     = uint64(256 * 1024 * 1024)
	defaultMaxNodes        = uint64(1_000_000)
	defaultSearchResults   = uint64(10_000)
	defaultMaxOutputBytes  = uint64(16 * 1024 * 1024)
	defaultMaxSourceBytes  = uint64(64 * 1024)
	defaultMaxPipeStages   = uint64(16)
	defaultMaxCommands     = uint64(64)
	defaultGCBatchSize     = uint64(256)
)

const (
	defaultOperationTimeout = 30 * time.Second
	defaultStagingTTL       = time.Hour
	defaultUploadTTL        = 15 * time.Minute
	defaultOrphanGrace      = time.Hour
)

// StorageKind selects the Rust storage adapter used by a Client.
type StorageKind string

const (
	// StorageMemory stores bytes in process memory and is intended for tests.
	StorageMemory StorageKind = "memory"
	// StorageLocal stores bytes under a configured host directory.
	StorageLocal StorageKind = "local"
	// StorageS3 stores external bytes in an S3-compatible bucket.
	StorageS3 StorageKind = "s3"
	// StorageOSS stores external bytes in a native Aliyun OSS bucket (spec 0015).
	StorageOSS StorageKind = "oss"
)

// DatabaseConfig configures the SDK-owned database pool.
type DatabaseConfig struct {
	URL      string
	Schema   string
	PoolSize uint32
	// Layout binds the logical contract to physical identifiers (spec 0014);
	// nil keeps the canonical managed layout.
	Layout *DatabaseLayout
}

func (config DatabaseConfig) String() string {
	return fmt.Sprintf("DatabaseConfig{URL:<redacted>, Schema:%q, PoolSize:%d}", config.Schema, config.PoolSize)
}

// GoString prevents %#v diagnostics from exposing database credentials.
func (config DatabaseConfig) GoString() string {
	return config.String()
}

// S3Config configures an S3-compatible storage adapter.
type S3Config struct {
	Endpoint        string
	Region          string
	Bucket          string
	AccessKeyID     string
	SecretAccessKey string
	PathStyle       bool
	Prefix          string
}

func (config S3Config) String() string {
	return fmt.Sprintf(
		"S3Config{Endpoint:%q, Region:%q, Bucket:%q, AccessKeyID:<redacted>, SecretAccessKey:<redacted>, PathStyle:%t, Prefix:%q}",
		config.Endpoint,
		config.Region,
		config.Bucket,
		config.PathStyle,
		config.Prefix,
	)
}

// GoString prevents %#v diagnostics from exposing storage credentials.
func (config S3Config) GoString() string {
	return config.String()
}

// OssConfig configures a native Aliyun OSS storage adapter (spec 0015).
//
// Endpoint serves server-side requests (use the internal endpoint inside the
// VPC); PresignEndpoint is used only to mint browser-reachable presigned URLs.
// SecurityToken carries STS credentials — long-lived processes should prefer
// environment/role-based refresh over a pinned expiring token.
type OssConfig struct {
	Endpoint               string
	PresignEndpoint        string
	Bucket                 string
	AccessKeyID            string
	AccessKeySecret        string
	SecurityToken          string
	ManagedPrefix          string
	AddressingStyle        string
	PresignAddressingStyle string
}

func (config OssConfig) String() string {
	return fmt.Sprintf(
		"OssConfig{Endpoint:%q, PresignEndpoint:%q, Bucket:%q, AccessKeyID:<redacted>, AccessKeySecret:<redacted>, SecurityToken:<redacted>, ManagedPrefix:%q, AddressingStyle:%q, PresignAddressingStyle:%q}",
		config.Endpoint,
		config.PresignEndpoint,
		config.Bucket,
		config.ManagedPrefix,
		config.AddressingStyle,
		config.PresignAddressingStyle,
	)
}

// GoString prevents %#v diagnostics from exposing storage credentials.
func (config OssConfig) GoString() string {
	return config.String()
}

func validateOssAddressingStyle(value string, constraint string) error {
	switch value {
	case "virtual", "path", "cname":
		return nil
	default:
		return configError("OSS addressing style must be virtual, path, or cname", constraint)
	}
}

// StorageConfig selects and configures one storage backend.
type StorageConfig struct {
	Kind      StorageKind
	LocalRoot string
	S3        *S3Config
	Oss       *OssConfig
}

// Limits configures bounded filesystem, search, shell, and lifecycle work.
// Zero fields use the documented HoltFS defaults.
type Limits struct {
	MaxFileSize          uint64
	MaxNodesPerWorkspace uint64
	GrepTimeout          time.Duration
	MaxFindResults       uint64
	MaxGrepResults       uint64
	MaxOutputBytes       uint64
	MaxSourceBytes       uint64
	MaxPipeStages        uint64
	MaxCommandCount      uint64
	OperationTimeout     time.Duration
	StagingTTL           time.Duration
	UploadTTL            time.Duration
	OrphanGrace          time.Duration
	GCBatchSize          uint64
}

// Config contains the connection and runtime policy needed to open one Client.
type Config struct {
	Database        DatabaseConfig
	Storage         StorageConfig
	InlineThreshold uint64
	Limits          Limits
	Migrate         bool
}

func (config Config) bindingConfig() (bindings.FfiConfig, error) {
	database := config.Database
	if database.URL == "" {
		return bindings.FfiConfig{}, configError("database URL must not be empty", "database_url")
	}
	if database.Schema == "" {
		database.Schema = defaultSchema
	}
	if database.PoolSize == 0 {
		database.PoolSize = defaultDatabasePool
	}
	var layoutJSON *string
	if database.Layout != nil {
		if err := database.Layout.validate(); err != nil {
			return bindings.FfiConfig{}, err
		}
		encoded, err := database.Layout.marshal()
		if err != nil {
			return bindings.FfiConfig{}, configError("failed to encode database layout", "database_layout")
		}
		layoutJSON = &encoded
	}
	inlineThreshold := config.InlineThreshold
	if inlineThreshold == 0 {
		inlineThreshold = defaultInlineThreshold
	}
	limits := config.Limits.withDefaults()
	if limits.MaxFileSize > math.MaxInt64-1 {
		return bindings.FfiConfig{}, configError(
			"max file size exceeds the Go reader helper range",
			"max_file_size",
		)
	}
	for _, field := range []struct {
		constraint string
		value      time.Duration
	}{
		{constraint: "grep_timeout", value: limits.GrepTimeout},
		{constraint: "operation_timeout", value: limits.OperationTimeout},
		{constraint: "staging_ttl", value: limits.StagingTTL},
		{constraint: "upload_ttl", value: limits.UploadTTL},
		{constraint: "orphan_grace", value: limits.OrphanGrace},
	} {
		if field.value <= 0 {
			return bindings.FfiConfig{}, configError("duration must be positive", field.constraint)
		}
	}

	storageKind := config.Storage.Kind
	if storageKind == "" {
		storageKind = StorageMemory
	}
	ffiConfig := bindings.FfiConfig{
		DatabaseUrl:           database.URL,
		DatabaseSchema:        database.Schema,
		DatabasePoolSize:      database.PoolSize,
		DatabaseLayout:        layoutJSON,
		StorageKind:           string(storageKind),
		S3PathStyle:           true,
		S3Prefix:              "",
		InlineThreshold:       inlineThreshold,
		MaxFileSize:           limits.MaxFileSize,
		MaxNodesPerWorkspace:  limits.MaxNodesPerWorkspace,
		GrepTimeoutNanos:      uint64(limits.GrepTimeout),
		MaxFindResults:        limits.MaxFindResults,
		MaxGrepResults:        limits.MaxGrepResults,
		MaxOutputBytes:        limits.MaxOutputBytes,
		MaxSourceBytes:        limits.MaxSourceBytes,
		MaxPipeStages:         limits.MaxPipeStages,
		MaxCommandCount:       limits.MaxCommandCount,
		OperationTimeoutNanos: uint64(limits.OperationTimeout),
		StagingTtlNanos:       uint64(limits.StagingTTL),
		UploadTtlNanos:        uint64(limits.UploadTTL),
		OrphanGraceNanos:      uint64(limits.OrphanGrace),
		GcBatchSize:           limits.GCBatchSize,
		Migrate:               config.Migrate,
	}
	switch storageKind {
	case StorageMemory:
	case StorageLocal:
		if config.Storage.LocalRoot == "" {
			return bindings.FfiConfig{}, configError("local storage root must not be empty", "local_root")
		}
		ffiConfig.LocalRoot = stringPointer(config.Storage.LocalRoot)
	case StorageS3:
		if config.Storage.S3 == nil {
			return bindings.FfiConfig{}, configError("S3 configuration is required", "s3")
		}
		s3 := config.Storage.S3
		required := []struct {
			constraint string
			value      string
		}{
			{constraint: "s3_endpoint", value: s3.Endpoint},
			{constraint: "s3_region", value: s3.Region},
			{constraint: "s3_bucket", value: s3.Bucket},
			{constraint: "s3_access_key_id", value: s3.AccessKeyID},
			{constraint: "s3_secret_access_key", value: s3.SecretAccessKey},
		}
		for _, field := range required {
			if field.value == "" {
				return bindings.FfiConfig{}, configError("required S3 configuration is empty", field.constraint)
			}
		}
		ffiConfig.S3Endpoint = stringPointer(s3.Endpoint)
		ffiConfig.S3Region = stringPointer(s3.Region)
		ffiConfig.S3Bucket = stringPointer(s3.Bucket)
		ffiConfig.S3AccessKeyId = stringPointer(s3.AccessKeyID)
		ffiConfig.S3SecretAccessKey = stringPointer(s3.SecretAccessKey)
		ffiConfig.S3PathStyle = s3.PathStyle
		ffiConfig.S3Prefix = s3.Prefix
	case StorageOSS:
		if config.Storage.Oss == nil {
			return bindings.FfiConfig{}, configError("OSS configuration is required", "oss")
		}
		oss := config.Storage.Oss
		required := []struct {
			constraint string
			value      string
		}{
			{constraint: "oss_endpoint", value: oss.Endpoint},
			{constraint: "oss_bucket", value: oss.Bucket},
			{constraint: "oss_access_key_id", value: oss.AccessKeyID},
			{constraint: "oss_access_key_secret", value: oss.AccessKeySecret},
		}
		for _, field := range required {
			if field.value == "" {
				return bindings.FfiConfig{}, configError("required OSS configuration is empty", field.constraint)
			}
		}
		addressingStyle := oss.AddressingStyle
		if addressingStyle == "" {
			addressingStyle = "virtual"
		}
		if err := validateOssAddressingStyle(addressingStyle, "oss_addressing_style"); err != nil {
			return bindings.FfiConfig{}, err
		}
		if oss.PresignAddressingStyle != "" {
			if err := validateOssAddressingStyle(oss.PresignAddressingStyle, "oss_presign_addressing_style"); err != nil {
				return bindings.FfiConfig{}, err
			}
		}
		managedPrefix := oss.ManagedPrefix
		if managedPrefix == "" {
			managedPrefix = "holtfs"
		}
		ffiConfig.OssEndpoint = stringPointer(oss.Endpoint)
		ffiConfig.OssPresignEndpoint = optionalString(oss.PresignEndpoint)
		ffiConfig.OssBucket = stringPointer(oss.Bucket)
		ffiConfig.OssAccessKeyId = stringPointer(oss.AccessKeyID)
		ffiConfig.OssAccessKeySecret = stringPointer(oss.AccessKeySecret)
		ffiConfig.OssSecurityToken = optionalString(oss.SecurityToken)
		ffiConfig.OssManagedPrefix = managedPrefix
		ffiConfig.OssAddressingStyle = addressingStyle
		ffiConfig.OssPresignAddressingStyle = optionalString(oss.PresignAddressingStyle)
	default:
		return bindings.FfiConfig{}, configError("storage kind must be memory, local, s3, or oss", "storage_kind")
	}
	return ffiConfig, nil
}

func (limits Limits) withDefaults() Limits {
	if limits.MaxFileSize == 0 {
		limits.MaxFileSize = defaultMaxFileSize
	}
	if limits.MaxNodesPerWorkspace == 0 {
		limits.MaxNodesPerWorkspace = defaultMaxNodes
	}
	if limits.GrepTimeout == 0 {
		limits.GrepTimeout = defaultOperationTimeout
	}
	if limits.MaxFindResults == 0 {
		limits.MaxFindResults = defaultSearchResults
	}
	if limits.MaxGrepResults == 0 {
		limits.MaxGrepResults = defaultSearchResults
	}
	if limits.MaxOutputBytes == 0 {
		limits.MaxOutputBytes = defaultMaxOutputBytes
	}
	if limits.MaxSourceBytes == 0 {
		limits.MaxSourceBytes = defaultMaxSourceBytes
	}
	if limits.MaxPipeStages == 0 {
		limits.MaxPipeStages = defaultMaxPipeStages
	}
	if limits.MaxCommandCount == 0 {
		limits.MaxCommandCount = defaultMaxCommands
	}
	if limits.OperationTimeout == 0 {
		limits.OperationTimeout = defaultOperationTimeout
	}
	if limits.StagingTTL == 0 {
		limits.StagingTTL = defaultStagingTTL
	}
	if limits.UploadTTL == 0 {
		limits.UploadTTL = defaultUploadTTL
	}
	if limits.OrphanGrace == 0 {
		limits.OrphanGrace = defaultOrphanGrace
	}
	if limits.GCBatchSize == 0 {
		limits.GCBatchSize = defaultGCBatchSize
	}
	return limits
}

func stringPointer(value string) *string {
	return &value
}
