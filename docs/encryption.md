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

There is no separate encryption passphrase. On account setup/login a random
per-user data key is created and stored in `user_keys` wrapped by a KEK derived
from the account's login password (PBKDF2-SHA256, 600k iterations). Signing in
unwraps it automatically and sets the HttpOnly key cookie; changing the
password re-wraps the same data key so existing backups stay readable.

Nodes receive the data key automatically over their authenticated heartbeat
(`node_key_push`), delivered to each owned node from the control plane while
the owner is signed in. Nodes store it in `~/.config/atrium/node-key.json`
(`0600`) on Linux and `%ProgramData%\atrium\node-key.json` on Windows. There
are no key files to copy or "send key" buttons. A node without a key refuses
to back up rather than upload plaintext.

## Threat model

| Adversary | Can read data? |
|---|---|
| Storage node operator | no — sees ciphertext, sizes, timings |
| Stolen disk from a node | no |
| Control plane database only | no — wrapped keys and ciphertext |
| Compromised control plane while unlocked | yes — it can derive/receive the key |
| Device key file theft | yes for that user's pool data |
| Lost device without a key file | no |

Repository password rotation (add a key) is cheap. Rotating the *data key*
means rewriting the repository; that is a separate, offline operation.

## Deliberate gaps

1. **Metadata is not fully hidden.** Object sizes and snapshot timing are
   visible. File names are encrypted because they live in tree blobs; the
   repository id is the owner name.
2. **No per-file access control inside a repository.** One owner, one
   repository. Sharing a single file means restoring/copying it, not granting a
   node read access.
3. **Portal operations require an unlocked session.** Browsing, downloading and
   uploading derive the repository password from the unlocked data key and run
   in-process in the control plane; uploaded bytes are encrypted into the
   repository before they reach storage, and the data key never goes to the
   browser.
4. **OIDC accounts have no local password.** Their data key is wrapped with a
   mesh-wide secret stored in rqlite, so a database compromise exposes those
   keys; local password accounts remain wrapped by the account password.

## What we removed

The previous design encrypted 1 MiB chunks with AES-256-GCM and wrapped a
per-user data key. That code is gone, along with the manifest format, per-chunk
placement and per-chunk repair. The snapshot engine is now the storage engine.
