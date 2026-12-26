# Encryption and threat model

## What is encrypted

The pool stores **restic-format repositories**. Encryption is the repository's,
not a bespoke chunk format:

- Every pack, index and snapshot is encrypted with the repository key
  (`AES-256-CTR` + `Poly1305-AES` in restic's format).
- File names, directory structure, sizes-inside-trees and metadata live inside
  encrypted tree blobs, so storage nodes cannot read paths or contents.
- The repository key is wrapped by a password with scrypt and stored in
  `keys/<id>`. A repository can have several wrapped keys, which makes rotation
  cheap.

What a storage node can still see: the repository id, object counts, object
sizes, and upload/read timing. Content hashes are hashes of ciphertext, so they
leak equality *within one repository* (that is how dedup works) but not across
repositories.

## Where the password comes from

The user's data key is the only secret:

```
repo_password = sha256("atrium-repo-password-v1" || data_key || owner)
```

There is no separate encryption passphrase. The data key is generated and held
by the **client component** in `~/.config/atrium/client-key.json` (mode 0600 on
Linux/macOS, `%ProgramData%\atrium\client-key.json` on Windows). It can be
backed up as an opaque encrypted vault blob on the server (`atrium client key
backup`) and restored locally on another device with the vault passphrase
(`atrium client key restore`).

Server components (`server`, `control`, `coord`, `storage`) never create,
unwrap, store or deliver data keys and cannot decrypt files. The control plane
does not store `user_keys`, never sets an `atrium_key` cookie, has no key-push
channel and exposes no `/api/keys` or `/api/keys/node-key` endpoints. Changing
the account password only updates credentials on the server; the client-held
key is untouched.

## Threat model

| Adversary | Can read data? |
|---|---|
| Storage node operator | no — sees ciphertext, sizes, timings |
| Stolen disk from a server or storage node | no |
| Control plane / metadata database | no — ciphertext and opaque vault blobs only |
| Compromised server process | no — no data key is ever present on a server |
| Compromised client process/device with its key | yes for that user's pool data |
| Lost device without a key/vault backup | no |

Repository password rotation (add a key) is cheap. Rotating the *data key*
means rewriting the repository; that is a separate, offline operation.

## Deliberate gaps

1. **Metadata is not fully hidden.** Object sizes and snapshot timing are
   visible. File names are encrypted because they live in tree blobs; the
   repository id is the owner name.
2. **No per-file access control inside a repository.** One owner, one
   repository. Sharing a single file means restoring/copying it, not granting a
   node read access.
3. **The web portal runs on the client.** Browsing, downloading and uploading
   are served by the client daemon on loopback, which derives the repository
   password from its local data key, encrypts/decrypts locally and streams
   results to the browser. The browser never receives the raw key. A future
   remote web gateway uses the same client-side crypto path.
4. **OIDC vs local accounts.** Both still need a client-held key; the server
   stores only the opaque client-encrypted vault blob, never a server-wrapped
   key.

## What we removed

The previous design encrypted 1 MiB chunks with AES-256-GCM and wrapped a
per-user data key. That code is gone, along with the manifest format, per-chunk
placement and per-chunk repair. The snapshot engine is now the storage engine.
