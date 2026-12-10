package holtfspg

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

const nilUUID = "00000000-0000-0000-0000-000000000000"

// newUUIDv4 returns a canonical random UUID.
func newUUIDv4() (string, error) {
	var raw [16]byte
	if _, err := rand.Read(raw[:]); err != nil {
		return "", fmt.Errorf("generate UUID: %w", err)
	}
	raw[6] = (raw[6] & 0x0f) | 0x40
	raw[8] = (raw[8] & 0x3f) | 0x80
	encoded := hex.EncodeToString(raw[:])
	return encoded[0:8] + "-" + encoded[8:12] + "-" + encoded[12:16] + "-" +
		encoded[16:20] + "-" + encoded[20:32], nil
}

func sha256Hex(data []byte) string {
	digest := sha256.Sum256(data)
	return hex.EncodeToString(digest[:])
}

func nowISO() string {
	return time.Now().UTC().Format(time.RFC3339Nano)
}

func guessMime(path string) string {
	name := strings.ToLower(baseName(path))
	switch {
	case strings.HasSuffix(name, ".md") || strings.HasSuffix(name, ".markdown"):
		return "text/markdown"
	case strings.HasSuffix(name, ".json"):
		return "application/json"
	case strings.HasSuffix(name, ".xml"):
		return "application/xml"
	case strings.HasSuffix(name, ".html") || strings.HasSuffix(name, ".htm"):
		return "text/html"
	case strings.HasSuffix(name, ".css"):
		return "text/css"
	case strings.HasSuffix(name, ".js") || strings.HasSuffix(name, ".mjs"):
		return "text/javascript"
	case strings.HasSuffix(name, ".ts"):
		return "text/typescript"
	case strings.HasSuffix(name, ".csv"):
		return "text/csv"
	case strings.HasSuffix(name, ".txt") || strings.HasSuffix(name, ".log"):
		return "text/plain"
	default:
		return "application/octet-stream"
	}
}

func isTextMime(mime string) bool {
	return strings.HasPrefix(mime, "text/") ||
		mime == "application/json" ||
		mime == "application/xml"
}

func decodeUTF8(data []byte, path string) (string, error) {
	if !utf8.Valid(data) {
		return "", invalidInputError(path+" is not valid UTF-8 text", "content_encoding")
	}
	return string(data), nil
}

func countOccurrences(haystack, needle string) int {
	if needle == "" {
		return 0
	}
	count := 0
	for offset := 0; offset <= len(haystack)-len(needle); {
		index := strings.Index(haystack[offset:], needle)
		if index < 0 {
			break
		}
		count++
		offset += index + len(needle)
	}
	return count
}

func marshalJSON(value any) ([]byte, error) {
	encoded, err := json.Marshal(value)
	if err != nil {
		return nil, internalError("failed to encode request payload")
	}
	return encoded, nil
}

func marshalJSONString(value any) (string, error) {
	encoded, err := marshalJSON(value)
	if err != nil {
		return "", err
	}
	return string(encoded), nil
}

// decodeJSON normalizes pgx native values and database/sql byte slices before
// unmarshalling into a typed target.
func decodeJSON(value any, target any) error {
	switch typed := value.(type) {
	case nil:
		return fmt.Errorf("null result")
	case []byte:
		return json.Unmarshal(typed, target)
	case string:
		return json.Unmarshal([]byte(typed), target)
	case json.RawMessage:
		return json.Unmarshal(typed, target)
	default:
		encoded, err := json.Marshal(value)
		if err != nil {
			return err
		}
		return json.Unmarshal(encoded, target)
	}
}

func anyInt64(value any) (int64, bool) {
	switch typed := value.(type) {
	case int64:
		return typed, true
	case int32:
		return int64(typed), true
	case int:
		return int64(typed), true
	case float64:
		return int64(typed), true
	case []byte:
		parsed, err := strconv.ParseInt(string(typed), 10, 64)
		return parsed, err == nil
	case string:
		parsed, err := strconv.ParseInt(typed, 10, 64)
		return parsed, err == nil
	default:
		return 0, false
	}
}

func positiveLimit(value int64, constraint string) (int64, error) {
	if value <= 0 {
		return 0, invalidInputError(constraint+" must be a positive integer", constraint)
	}
	return value, nil
}

// pgTextArrayLiteral renders a PostgreSQL text[] literal. Content keys are
// plain ASCII, but the escaping keeps the helper correct for any input.
func pgTextArrayLiteral(values []string) string {
	var builder strings.Builder
	builder.WriteByte('{')
	for index, value := range values {
		if index > 0 {
			builder.WriteByte(',')
		}
		builder.WriteByte('"')
		for _, r := range value {
			if r == '"' || r == '\\' {
				builder.WriteByte('\\')
			}
			builder.WriteRune(r)
		}
		builder.WriteByte('"')
	}
	builder.WriteByte('}')
	return builder.String()
}

// operationContext is the JSON context handed to every mutating kernel call.
type operationContext struct {
	Actor               string  `json:"actor"`
	IdempotencyKey      *string `json:"idempotency_key,omitempty"`
	SemanticFingerprint *string `json:"semantic_fingerprint,omitempty"`
}

func makeOperationContext(actor, idempotencyKey, semanticFingerprint string) operationContext {
	context := operationContext{Actor: actor}
	if idempotencyKey != "" {
		key := idempotencyKey
		context.IdempotencyKey = &key
	}
	if semanticFingerprint != "" {
		fingerprint := semanticFingerprint
		context.SemanticFingerprint = &fingerprint
	}
	return context
}

type revisionFingerprintPayload struct {
	Base      *string `json:"base"`
	Hash      string  `json:"hash"`
	Integrity string  `json:"integrity"`
	Mime      string  `json:"mime"`
	Operation string  `json:"operation"`
	Ownership string  `json:"ownership"`
	Size      int64   `json:"size"`
	Status    string  `json:"status"`
	Storage   string  `json:"storage"`
}

func revisionFingerprint(revision StagedRevision) (string, error) {
	return marshalJSONString(revisionFingerprintPayload{
		Base:      revision.BaseRevisionID,
		Hash:      revision.ContentHash,
		Integrity: string(revision.IntegrityStatus),
		Mime:      revision.MimeType,
		Operation: revision.Operation,
		Ownership: string(revision.ContentOwnership),
		Size:      revision.SizeBytes,
		Status:    revision.Status,
		Storage:   string(revision.Content.Storage),
	})
}

type writeAtPathPayload struct {
	Operation string `json:"operation"`
	Path      string `json:"path"`
	Revision  string `json:"revision"`
	Workspace string `json:"workspace"`
}

func writeAtPathFingerprint(path string, revision StagedRevision, workspace string) (string, error) {
	revisionJSON, err := revisionFingerprint(revision)
	if err != nil {
		return "", err
	}
	return marshalJSONString(writeAtPathPayload{
		Operation: "write_at_path",
		Path:      path,
		Revision:  revisionJSON,
		Workspace: workspace,
	})
}

type editFingerprintPayload struct {
	New       string `json:"new"`
	Old       string `json:"old"`
	Operation string `json:"operation"`
	Path      string `json:"path"`
	Workspace string `json:"workspace"`
}

func editFingerprint(path, oldText, newText, workspace string) (string, error) {
	return marshalJSONString(editFingerprintPayload{
		New:       newText,
		Old:       oldText,
		Operation: "edit",
		Path:      path,
		Workspace: workspace,
	})
}

func detailMap(detail any) map[string]any {
	switch typed := detail.(type) {
	case map[string]any:
		return typed
	case []byte:
		var decoded map[string]any
		if err := json.Unmarshal(typed, &decoded); err == nil {
			return decoded
		}
	case string:
		var decoded map[string]any
		if err := json.Unmarshal([]byte(typed), &decoded); err == nil {
			return decoded
		}
	}
	return nil
}

func detailString(detail any, key string) (string, bool) {
	fields := detailMap(detail)
	if fields == nil {
		return "", false
	}
	value, ok := fields[key].(string)
	return value, ok
}

func detailNode(detail any) (Node, bool) {
	fields := detailMap(detail)
	if fields == nil {
		return Node{}, false
	}
	receipt, ok := fields["current_only_result"].(map[string]any)
	if !ok {
		return Node{}, false
	}
	rawNode, ok := receipt["node"]
	if !ok {
		return Node{}, false
	}
	encoded, err := json.Marshal(rawNode)
	if err != nil {
		return Node{}, false
	}
	var node Node
	if err := json.Unmarshal(encoded, &node); err != nil {
		return Node{}, false
	}
	return node, true
}

func nullableString(value string) *string {
	if value == "" {
		return nil
	}
	copy := value
	return &copy
}
