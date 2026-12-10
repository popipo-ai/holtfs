package holtfspg

import (
	"regexp"
	"strings"
	"unicode"
)

// MaxSegmentBytes is the maximum UTF-8 byte length of a path segment.
const MaxSegmentBytes = 255

var (
	schemaIdentifier = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)
	canonicalUUID    = regexp.MustCompile(`^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$`)
)

func hasControlCharacter(value string) bool {
	for _, r := range value {
		if unicode.IsControl(r) {
			return true
		}
	}
	return false
}

func rejectPath(input, message, hint string) *Error {
	path := input
	if input == "" {
		path = "<empty>"
	}
	return newError("invalid_path", message, &hint, &path, stringPointer("workspace_path"), false)
}

// ValidateWorkspacePath validates and returns a canonical absolute workspace
// path. Relative paths, empty paths, `.`/`..` segments, empty segments,
// trailing slashes (except the root), NUL and every Unicode Cc control
// character, and segments longer than 255 UTF-8 bytes are rejected.
func ValidateWorkspacePath(input string) (string, error) {
	if input == "" {
		return "", rejectPath(input, "path is empty", "use `/` for the workspace root")
	}
	if !strings.HasPrefix(input, "/") {
		return "", rejectPath(input, "path is relative", "paths must start with `/`")
	}
	if hasControlCharacter(input) {
		return "", rejectPath(
			input,
			"path contains a control character",
			"remove the control character; control characters are rejected, not escaped",
		)
	}
	if len(input) > 1 && strings.HasSuffix(input, "/") {
		return "", rejectPath(input, "path has a trailing `/`", "drop the trailing slash")
	}
	if input != "/" {
		segments := strings.Split(input[1:], "/")
		for _, segment := range segments {
			if segment == "" {
				return "", rejectPath(
					input,
					"path contains an empty segment",
					"remove duplicate `/` separators",
				)
			}
			if segment == "." || segment == ".." {
				return "", rejectPath(
					input,
					"path contains `.` or `..`",
					"resolve `.` and `..` before calling; they are rejected, not normalized",
				)
			}
			if len(segment) > MaxSegmentBytes {
				return "", rejectPath(
					input,
					"segment exceeds 255 bytes",
					"shorten the file or directory name",
				)
			}
		}
	}
	return input, nil
}

// ValidateUUID validates a canonical UUID-shaped identifier.
func ValidateUUID(value, constraint string) (string, error) {
	if !canonicalUUID.MatchString(value) {
		message := "invalid UUID: " + value
		hint := "pass a canonical UUID string, e.g. 0198c511-4328-7a41-8ea2-cb554956d245"
		return "", newError("invalid_input", message, &hint, nil, &constraint, false)
	}
	return value, nil
}

// ValidateActor validates an actor identity: non-empty and free of control
// characters.
func ValidateActor(actor string) (string, error) {
	if actor == "" {
		hint := "pass an actor such as `agent:<session>/<turn>`"
		return "", newError("invalid_input", "actor must be a non-empty string", &hint, nil, stringPointer("actor"), false)
	}
	if hasControlCharacter(actor) {
		hint := "remove control characters from the actor identity"
		return "", newError("invalid_input", "actor contains a control character", &hint, nil, stringPointer("actor"), false)
	}
	return actor, nil
}

// ValidateSchemaName validates a PostgreSQL schema identifier against the
// unquoted grammar.
func ValidateSchemaName(schema string) (string, error) {
	if !schemaIdentifier.MatchString(schema) {
		message := "invalid PostgreSQL identifier: " + schema
		hint := "use characters matching [A-Za-z_][A-Za-z0-9_]*"
		return "", newError("invalid_input", message, &hint, nil, stringPointer("pg_identifier"), false)
	}
	return schema, nil
}

// QuotePgIdent validates and double-quotes a PostgreSQL identifier.
func QuotePgIdent(ident string) (string, error) {
	if _, err := ValidateSchemaName(ident); err != nil {
		return "", err
	}
	return `"` + ident + `"`, nil
}

// ValidateObjectKey validates a canonical relative object key.
func ValidateObjectKey(key, constraint string) (string, error) {
	if key == "" {
		hint := "pass a relative object key without a leading slash"
		return "", newError("invalid_path", "object key must be a non-empty string", &hint, nil, &constraint, false)
	}
	if strings.HasPrefix(key, "/") || strings.ContainsRune(key, '\x00') || hasControlCharacter(key) {
		hint := "use a relative key with no leading slash, NUL, or control characters"
		return "", newError("invalid_path", "object key is not a canonical relative key", &hint, nil, &constraint, false)
	}
	for _, segment := range strings.Split(key, "/") {
		if segment == "" || segment == "." || segment == ".." {
			hint := "remove empty/`.`/`..` segments from the key"
			return "", newError(
				"invalid_path",
				"object key contains an empty, `.` or `..` segment",
				&hint,
				nil,
				&constraint,
				false,
			)
		}
	}
	return key, nil
}

var reservedAdoptPrefixes = []string{"content/", "staging/"}

// ValidateAdoptedObjectKey validates an adopt key: a canonical key outside the
// reserved managed prefixes.
func ValidateAdoptedObjectKey(key string) (string, error) {
	if _, err := ValidateObjectKey(key, "adopted_object_key"); err != nil {
		return "", err
	}
	for _, prefix := range reservedAdoptPrefixes {
		if key == strings.TrimSuffix(prefix, "/") || strings.HasPrefix(key, prefix) {
			message := "reserved managed prefix cannot be adopted: " + prefix
			hint := "adopt only host-owned objects outside `content/` and `staging/`"
			return "", newError("invalid_input", message, &hint, nil, stringPointer("adopted_object_key"), false)
		}
	}
	return key, nil
}

// ValidateObjectLocator validates a locator supplied to a storage backend.
func ValidateObjectLocator(locator ObjectLocator) (ObjectLocator, error) {
	switch locator.Kind {
	case LocatorKindManaged:
		if _, err := ValidateObjectKey(locator.LogicalKey, "object_locator"); err != nil {
			return ObjectLocator{}, err
		}
	case LocatorKindBorrowed:
		if _, err := ValidateObjectKey(locator.ObjectKey, "object_locator"); err != nil {
			return ObjectLocator{}, err
		}
	default:
		return ObjectLocator{}, invalidInputError("unknown object locator kind", "object_locator")
	}
	return locator, nil
}

// ValidateNameGlob validates a basename glob used by Find.
func ValidateNameGlob(glob string) (string, error) {
	if glob == "" || strings.Contains(glob, "/") || hasControlCharacter(glob) {
		hint := "use a non-empty find pattern without `/` or control characters"
		return "", newError("invalid_input", "invalid basename glob", &hint, nil, stringPointer("name_glob"), false)
	}
	return glob, nil
}

// ValidateGrepPattern validates a grep pattern: non-empty and free of control
// characters.
func ValidateGrepPattern(pattern string) (string, error) {
	if pattern == "" || hasControlCharacter(pattern) {
		hint := "pass a non-empty pattern without control characters"
		return "", newError("invalid_input", "invalid grep pattern", &hint, nil, stringPointer("grep_pattern"), false)
	}
	return pattern, nil
}

// locatorForContent rebuilds a locator from a stored content key and its
// ownership.
func locatorForContent(contentKey string, ownership ContentOwnership) ObjectLocator {
	if ownership == ContentOwnershipManaged {
		return ManagedLocator(contentKey)
	}
	return BorrowedLocator(contentKey)
}

// parentPath returns the parent of a validated, non-root path (`/` for
// top-level entries).
func parentPath(path string) string {
	index := strings.LastIndex(path, "/")
	if index <= 0 {
		return "/"
	}
	return path[:index]
}

// baseName returns the basename of a validated, non-root path.
func baseName(path string) string {
	index := strings.LastIndex(path, "/")
	return path[index+1:]
}

// joinPath joins a parent path and a validated segment.
func joinPath(parent, segment string) string {
	if parent == "/" {
		return "/" + segment
	}
	return parent + "/" + segment
}
