-- OpenTelemetry trace id of the request, NULL when it was not traced.
ALTER TABLE audit_log ADD COLUMN trace_id TEXT;
