# Access Control

Arca implements a role-based access control (RBAC) system inspired by AWS IAM. This page explains the identity model, how authentication works, and how permissions are granted to users.

## Identity Model

The access control system is built around four entities: **users**, **credentials**, **teams**, and **grants**.

<div class="arca-figure">
--8<-- "assets/diagrams/identity-model.svg"
</div>

### Users

A **user** represents an identity in the system. Users have a unique `username` and an optional description. Users don't have passwords: authentication is handled through credentials.

A special **root** user is created automatically at database initialization. The root user has `AdministratorAccess` and cannot be modified or deleted.

### Credentials

A **credential** is an access key / secret key pair used to authenticate S3 and Admin API requests via AWS SigV4 signatures. Each credential belongs to exactly one user, but a user can have multiple credentials.

This design is intentional: a single user might need separate credentials for different contexts (CLI usage, an application, a CI/CD pipeline) without creating separate user identities for each.

Each credential also has an **`active`** flag: disabled credentials are rejected at authentication time without deleting them.

A credential carries **no privileges of its own**. Everything a request is allowed to do is determined by the user that owns the credential: the root user has implicit full access, and every other user is authorized through its grants. This applies to the `/admin/*` endpoints and the web console as well, which a non-root user reaches only when a grant allows the corresponding `arca:*` action.

### Teams

A **team** is a named group of users. Teams have no permissions of their own, they serve as a way to assign the same set of grants to multiple users at once. A user can belong to any number of teams.

### Grants

A **grant** is a named policy that defines what actions are allowed (or denied). Each grant contains a JSON **policy document** following the AWS IAM policy syntax:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:GetObject", "s3:ListBucket"],
      "Resource": ["*"]
    }
  ]
}
```

Grants can be attached directly to users or to teams. Three built-in grants are created at database initialization:

| Grant | Description |
|-------|-------------|
| **AdministratorAccess** | Full access to all operations (S3 + Admin API) |
| **S3FullAccess** | Full access to all S3 operations |
| **S3ReadOnlyAccess** | Read-only access to S3: every `Get*` and `List*` S3 action (objects and their versions, tags, attributes, retention and legal hold, bucket listings and configurations) plus `arca:GetBucketCompression` |

Built-in grants cannot be modified or deleted.

Every S3 operation maps to its AWS action: a bucket configuration has its own pair (`s3:GetLifecycleConfiguration` / `s3:PutLifecycleConfiguration`, `s3:GetBucketVersioning` / `s3:PutBucketVersioning`, ...), object tags, retention and legal hold have theirs, and a request naming a `versionId` needs the `*Version*` variant (`s3:GetObjectVersion`, `s3:DeleteObjectVersion`). `s3:CreateBucket` only creates buckets, `s3:ListBucket` only lists objects and `s3:GetObject` only reads object content. The full list is in the [Admin API reference](../reference/admin-api.md#policy-document-format).

## Authentication Flow

Every S3 and Admin API request goes through this authentication flow:

<div class="arca-figure">
--8<-- "assets/diagrams/auth-flow.svg"
</div>

The SigV4 signature is verified against the credential's secret key. If valid, the credential resolves to a user, and the user's effective permissions determine whether the request is allowed.

## Effective Grants

A user's **effective grants** are the union of:

1. **Direct grants** attached to the user via `user_grants`
2. **Team grants** from all teams the user belongs to, via `team_members` + `team_grants`

<div class="arca-figure">
--8<-- "assets/diagrams/effective-grants.svg"
</div>

Policy evaluation follows the standard IAM logic:

1. Collect all `Statement` entries from all effective grants
2. If **any** statement explicitly **denies** the action, the request is denied
3. If **any** statement explicitly **allows** the action, the request is allowed
4. Otherwise, the request is denied (default deny)

!!! note
    The root user bypasses policy evaluation entirely. All requests from the root user are allowed regardless of grant configuration.

## Operations That Touch Other Objects

A request is authorized on the bucket and key it addresses, percent-decoded as the server decodes them (`privat%65/s` is checked as `private/s`): for a virtual-hosted request (`Host: bucket.<domain>`, with `[server] domain` set) that is the bucket in the host and the key in the path, exactly as the server executes it. Some operations also read or destroy objects named elsewhere in the request, and each of those objects is checked too:

| Operation | Additional permission |
|-----------|-----------------------|
| CopyObject, UploadPartCopy | `s3:GetObject` on the `x-amz-copy-source` object (`s3:GetObjectVersion` when it names a version) |
| DeleteObjects | `s3:DeleteObject` on every key in the body (`s3:DeleteObjectVersion` for an entry with a `VersionId`), instead of a single check on the bucket: the keys the caller may not delete come back as `AccessDenied` entries of the `DeleteResult`, and a request in which no key is deletable is refused with `403` |
| `x-amz-tagging` on PutObject or CreateMultipartUpload, CopyObject with `x-amz-tagging-directive: REPLACE` | `s3:PutObjectTagging` on the object |
| Object-lock headers on PutObject (`x-amz-object-lock-mode`, `-retain-until-date`, legal hold) | `s3:PutObjectRetention` / `s3:PutObjectLegalHold` on the object |
| `x-amz-bypass-governance-retention: true` (DeleteObject of a version, PutObjectRetention) | `s3:BypassGovernanceRetention` on the object; without it the header is ignored and GOVERNANCE retention applies |
| `POST /admin/archive` | `arca:CreateArchive` to use the endpoint, plus `s3:GetObject` on every requested key: one unreadable key refuses the whole archive |

These refusals come before any existence check, so they never reveal whether the source bucket or key exists.

## Managing Access Control

Access control can be managed through three interfaces:

- **CLI** (`arca user`, `arca credential`) for offline administration
- **Admin API** (`/admin/users`, `/admin/teams`, `/admin/grants`) for programmatic access
- **Web Console** for visual management

### CLI

The CLI operates directly on the database and works even when the server is stopped.

```bash
# Create a user: the command prints its user ID
arca user create alice --description "Backend developer"

# Create a credential for the user, by user ID
arca credential add --user <ALICE_USER_ID> --description "Alice's CLI key"

# List users and credentials
arca user list
arca credential list
```

!!! warning
    The `arca credential add --user` flag links the credential to a user, given by its ID. If omitted, it defaults to `root`, and the credential has full access.

### Admin API

The Admin API provides full CRUD for users, teams, grants, and their relationships. All endpoints require SigV4 authentication with an admin credential.

**Users**: `GET/POST /admin/users`, `GET/PUT/DELETE /admin/users/{id}`

**Teams**: `GET/POST /admin/teams`, `GET/PUT/DELETE /admin/teams/{id}`

**Grants**: `GET/POST /admin/grants`, `GET/PUT/DELETE /admin/grants/{id}`

**Credentials**: `GET/POST /admin/users/{id}/credentials`

**Memberships**: `PUT/DELETE /admin/teams/{team_id}/members/{user_id}`

**Grant attachments**: `PUT/DELETE /admin/users/{user_id}/grants/{grant_id}`, `PUT/DELETE /admin/teams/{team_id}/grants/{grant_id}`

**Effective grants**: `GET /admin/users/{user_id}/effective-grants`

### Web Console

The web console provides a visual interface for managing users, teams, and grants. Use the sidebar navigation to access each section. The console uses dual-list shuttle components for managing team memberships and grant attachments, allowing drag-and-drop or click-based assignment.

## Example Setup

Here's a typical setup for a team with different access levels:

```bash
# 1. Create users (each command prints the user ID)
arca user create alice --description "Backend developer"
arca user create bob --description "Data analyst"

# 2. Create credentials (privileges come from each user's grants)
arca credential add --user <ALICE_USER_ID> --description "Alice CLI"
arca credential add --user <BOB_USER_ID> --description "Bob CLI"
```

Then, using the Admin API or web console:

1. Create a team called `data-team`
2. Add both `alice` and `bob` to `data-team`
3. Attach `S3ReadOnlyAccess` to `data-team` (both users can read)
4. Attach `S3FullAccess` directly to `alice` (alice can also write)

The result:

| User | Direct Grants | Team Grants (via data-team) | Effective Access |
|------|---------------|----------------------------|------------------|
| alice | S3FullAccess | S3ReadOnlyAccess | Full S3 read/write |
| bob | (none) | S3ReadOnlyAccess | S3 read only |

## Ownership

The **username** of the user that makes a request is recorded as owner on what the request creates: buckets, objects (PutObject, CopyObject, CompleteMultipartUpload), delete markers and multipart uploads (the initiator). It is reported as `Owner` (and `Initiator`) in ListObjects, ListObjectsV2 with `fetch-owner=true`, ListObjectVersions, ListParts and ListMultipartUploads, and as `principalId` in notification events. A CopyObject is owned by the user who copies, a multipart object by the user who completes the upload.

Ownership is informational, it does not affect access control (grants govern all permission checks). Some limits to know:

- Buckets, objects and uploads created before this behaviour existed keep `root`: the writer was never recorded.
- Lifecycle expiration (which creates delete markers on its own) and `arca recover` (sidecars carry no owner) write `root`.
- An object replicated by a peer or by anti-entropy keeps the owner of the node that took the write; an object replicated to another Arca through bucket replication is owned by the replication credential's user on the destination.
- The owner is a name, not a reference: renaming a user does not rewrite it, and a deleted user's name can be reused.
