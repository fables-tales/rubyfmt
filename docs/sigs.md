# Signing rubyfmt's history

rubyfmt keeps detached signatures for every commit on `trunk` and every tag in
[`.sigs/`](../.sigs/README.md). Nothing in git history is rewritten to add them. Each file can
hold signatures from several people. New signatures are post-quantum (ML-DSA-65+Ed25519,
OpenPGP v6), made with [Sequoia](https://sequoia-pgp.org/) (`sq`).

This guide covers setting up a signing key, adding your signatures, and getting the other
signers to trust your key.

## 1. Install sq

```sh
brew install sequoia-sq        # macOS
cargo install sequoia-sq       # anywhere with a Rust toolchain
```

Distribution packages can be too old. Check that your `sq` can make post-quantum keys:

```sh
sq key generate --help | grep mldsa65-ed25519
```

If that prints nothing, install a newer `sq`.

gpg is optional. `--verify` uses it to check the older, gpg-made signatures, and accepts
them only if your gpg keyring trusts their key.

## 2. Make a post-quantum key

```sh
sq key generate --own-key \
    --name "Your Name" --email you@example.org \
    --profile rfc9580 --cipher-suite mldsa65-ed25519
```

Choose a password when asked. The key expires after 3 years by default (`--expiration` changes
that). Then find its fingerprint:

```sh
sq key list
```

Look for the 64-hex-digit fingerprint next to your name, then check that the key is post-quantum:

```sh
sq cert export --cert <fingerprint> | sq inspect | grep 'Public-key algo'
```

Each line should say `ML-DSA-65+Ed25519` (or `ML-KEM-768+X25519` for the encryption subkey).

Keep a backup of the secret key somewhere safe:

```sh
sq key export --cert <fingerprint> > rubyfmt-signing-key.secret.pgp   # store offline, not in the repo
```

## 3. Tell the repo which key to use

In your rubyfmt checkout:

```sh
git config sigs.key <fingerprint>
```

That setting only applies to your clone. You can also pass `-k <fingerprint>` on each run.

## 4. Sign

```sh
script/sign_history
```

It asks for your key's password once, then adds your signature to every commit and tag file
that doesn't have one yet. Other people's signatures stay as they are. It also writes your
public key to `.sigs/keys/<fingerprint>.asc`. The first run covers all of history and takes a
few minutes. Later runs only sign what's new.

To run it without a prompt (in a script, for example), put the password in a file that only
you can read:

```sh
SQ_PASSWORD_FILE=~/.config/rubyfmt-sq-password script/sign_history
```

Then check the result:

```sh
script/sign_history --verify
```

Every file should come back good, and your key should appear on a `signer:` line marked
`yours`. Commit `.sigs/` and open a PR as usual. The commit that adds signatures can't contain
its own signature, so it gets signed on the next run.

## 5. Get your key trusted

`--verify` doesn't trust a key just because it's in `.sigs/keys/`: anyone who can push could
put one there. Until the other signers link your key, your signatures show up for them on an
`also:` line, or as `UNTRUSTED` in files that only you have signed.

1. Send your fingerprint to the existing signers over a channel they already trust: in person,
   on a call, or a signed message. Don't rely only on the PR.
2. Each of them compares it with the file in the repo, then links it:

   ```sh
   sq cert import .sigs/keys/<your fingerprint>.asc
   sq pki link add --cert=<your fingerprint> --all
   ```

   A signer who verifies with gpg instead can run
   `gpg --import .sigs/keys/<fpr>.asc && gpg -u <their key> --quick-lsign-key <fpr>`.
   (gpg can only do this for v4 keys. It can't read post-quantum ones.)

3. Do the same in the other direction for each existing signer's key in `.sigs/keys/`, after
   checking their fingerprint with them.

## Day to day

- After new commits land on `trunk` or a tag is pushed, run `script/sign_history` and commit
  `.sigs/`.
- If a tag is moved, the next run replaces that tag's old signatures with yours, because they
  cover a statement that's no longer true. Everyone else then needs to sign that tag again.
- `script/sign_history --verify -v` lists every failing file. Without `-v` you get a summary
  grouped by cause.

## If your key is lost or compromised

Revoke it with `sq key revoke --cert <fingerprint> --reason compromised --message "..."`
(or `--reason superseded` if you're only replacing it). Revoking needs the secret key, so keep
that backup. Then:

1. Update the public key in the repo with
   `sq cert export --cert <fingerprint> > .sigs/keys/<fingerprint>.asc` and commit it.
2. Ask the other signers to import it again and retract their link:
   `sq pki link retract --cert=<fingerprint> --all`.
3. Set up a new key from step 2.
