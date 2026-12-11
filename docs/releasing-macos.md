# Releasing Kiln for macOS

`scripts/release-macos.sh` builds `target/release/packages/Kiln-<version>-arm64.dmg`: Kiln.app signed
with your Developer ID under the hardened runtime, in a signed disk image, both notarised by Apple
and stapled, plus the image's `.sha256`. Apple silicon, macOS 12 or later.

To build for your own Mac you need none of this: `scripts/bundle-macos.sh` (see the README).

## One-off setup (only you can do this)

### 1. Join the Apple Developer Program

Enrol at <https://developer.apple.com/programs/enroll/> (paid, yearly; your Apple Account needs
two-factor authentication). Wait until the membership is active, then note your **Team ID** (ten
characters) from <https://developer.apple.com/account> → *Membership details*.

Without a paid membership there is no notarisation, only `--rehearse`.

### 2. Create the Developer ID Application certificate (no Xcode needed)

Do this on the Mac that will make releases: the private key is made here and stays here. Only the
team's **Account Holder** can create this certificate.

1. Open **Keychain Access** (search for it in Spotlight).
2. Menu **Keychain Access → Certificate Assistant → Request a Certificate From a Certificate
   Authority…**. Enter your email address and a name for the key, leave *CA Email Address* empty,
   choose **Saved to disk**, and save the `.certSigningRequest` file.
3. At <https://developer.apple.com/account/resources/certificates> press **+**, choose **Developer
   ID** under *Software*, continue, and pick **Developer ID Application** (not *Installer*). If it
   asks for an intermediary, take **G2 Sub-CA**.
4. Upload the request file, download the `.cer`, and double-click it to add it to your **login**
   keychain.
5. Check that macOS sees an identity:

   ```sh
   security find-identity -v -p codesigning
   ```

   You want a line like `"Developer ID Application: Your Name (TEAMID)"`. If it says
   `0 valid identities found` but the certificate is in Keychain Access, either Apple's intermediate
   certificate is missing (install *Developer ID - G2* from
   <https://www.apple.com/certificateauthority/>) or the private key is (the request was made on
   another Mac or keychain).
6. Back it up: in Keychain Access → *My Certificates*, right-click the identity → **Export** as
   `.p12` with a strong password, and keep it in your password manager. Apple allows only five of
   these certificates, and a lost private key cannot be downloaded again.

### 3. Store the notarisation credentials in your keychain

1. At <https://account.apple.com> → *Sign-In and Security* → *App-Specific Passwords*, create one
   (call it `kiln-notary`).
2. Run this, and paste the password **when it asks**:

   ```sh
   xcrun notarytool store-credentials kiln-notary --apple-id you@example.com --team-id TEAMID
   ```

   Do not pass `--password` on the command line: it would end up in your shell history.

The release script only ever names the profile. The password stays in the keychain; nothing secret
goes in the repository, an argument or a log.

### 4. Tools

The Command Line Tools (`xcode-select --install`), Rust, and for publishing `gh`, signed in
(`gh auth login`).

## Make a release

1. Set `version` under `[workspace.package]` in `Cargo.toml`, run `cargo build` so `Cargo.lock`
   follows, and commit both. (The first release can keep the version already there.) The tree must be
   clean.
2. Run:

   ```sh
   caffeinate -is scripts/release-macos.sh
   ```

   It first lists everything that is missing, then builds, signs, notarises the app, notarises the
   image, and checks the result. `caffeinate` stops the Mac sleeping during the wait.

   - The first time, macOS asks whether `codesign` may use your key: **Always Allow**.
   - Notarisation usually takes minutes; a new team's first submissions can take hours.
   - Nothing reaches `target/release/packages/` unless every check passes.

With more than one Developer ID Application certificate, set `KILN_SIGN_IDENTITY` to the SHA-1 the
script lists. `KILN_NOTARY_PROFILE` names a profile other than `kiln-notary`.

## Check an image

```sh
scripts/check-macos-release.sh path/to/Kiln-0.1.0-arm64.dmg
```

It ends with `distributable`, or says `not distributable:` and why, and exits non-zero.

## Publish

```sh
caffeinate -is scripts/release-macos.sh --publish
```

This does the whole release again and then, only if the checks pass, creates the tag `v<version>`,
pushes it to `origin`, and creates a **draft** GitHub release with the image and its `.sha256`. It
refuses if the tag or the release already exists, or the tree is not clean.

A draft is not visible to the public. Download the image from it, try it (below), then press
**Publish release**. The repository is private, so a published release is visible to collaborators
only; a public download needs somewhere else to host the file.

To withdraw a draft and release the same version again:

```sh
gh release delete v<version>
git push origin :refs/tags/v<version> && git tag -d v<version>
```

## Try the first real release

The scripts check signatures and tickets; they cannot check what a person sees. Do this once, ideally
on another Mac (or a new user account), with an image **downloaded through a browser** so that it is
quarantined:

- Open the image, drag Kiln to Applications, open it: at most the usual "downloaded from the
  Internet, open?" question, never "cannot be opened".
- Repeat the first launch with the network off.
- A terminal runs your shell; an agent turn runs; the git diff shows.
- With notifications enabled in Settings, a finished turn shows one.
- In a Kiln terminal, `osascript -e 'tell application "Finder" to get name of home'`: macOS asks
  whether Kiln may control Finder.
- An agent's HTML preview renders (it needs Chrome installed).

Switching a Mac between a locally built Kiln (ad-hoc signed) and a released one can make macOS ask
for permissions again: same bundle id, different signature.

## When notarisation is rejected

The release stops and prints Apple's log. Read `issues[]`: each names a file and the reason. Usual
causes are an unsigned or ad-hoc nested executable, no hardened runtime, no secure timestamp, or
`get-task-allow`. Fix it, commit, and run the release again.

If it fails before there is a log:

- *"A required agreement is missing or has expired"* (HTTP 403): accept the new agreement at
  <https://developer.apple.com/account>.
- *"No Keychain password item found"*: redo step 3.
- *HTTP 401*: the app-specific password was revoked (changing your Apple Account password revokes
  them); make a new one and redo step 3.

To look again later:

```sh
xcrun notarytool history --keychain-profile kiln-notary
xcrun notarytool log <submission-id> --keychain-profile kiln-notary
```

## Rehearse without Apple credentials

```sh
caffeinate -is scripts/release-macos.sh --rehearse
scripts/check-macos-release.sh --rehearsal target/release/packages/Kiln-<version>-arm64-UNNOTARISED.dmg
```

The same build, bundle, hardened runtime, entitlements and image, signed ad hoc and not notarised.
**Do not give a rehearsal image to anyone**: other Macs will block it. `--allow-dirty` builds with
uncommitted changes.

## Entitlements

`assets/macos/Kiln.entitlements` is the whole set, and the check rejects any other. It holds only
`com.apple.security.automation.apple-events`, so that programs run from Kiln's terminals and agents
can ask to control other apps. Kiln has no camera, microphone, calendar or similar entitlements, so
macOS may refuse those to a program run inside it; add one when something needs it, with the reason
beside it (and its usage description in `scripts/bundle-macos.sh`).

## Changing the scripts

`scripts/test-release-macos.sh` runs the release and the check with Apple's tools and `gh` stubbed:
no account, network or cargo build, a couple of minutes.
