# REL1: A signed, notarised macOS release

Status: ready-for-agent (the last step needs the owner's Apple credentials)
Areas: `scripts/`, `assets/macos/`, docs. No Rust changes expected.

## Problem Statement

Kiln.app is only ad-hoc signed (`scripts/bundle-macos.sh`, ticket MAC1), which is enough on the Mac
that built it and nowhere else. A copy that is downloaded or sent to another Mac is blocked by
Gatekeeper. There is no file to hand someone, and no repeatable way to make one.

## Solution

One command, `scripts/release-macos.sh`, turns a clean checkout into
`target/release/packages/Kiln-<version>-arm64.dmg`: Kiln.app signed with a Developer ID
Application certificate under the hardened runtime, in a signed disk image that Apple has notarised,
with the ticket stapled. A person who downloads it can open it and drag Kiln to Applications with no
Gatekeeper override, online or offline.

The same command can rehearse without Apple credentials, producing a clearly marked image that must
not be distributed. Publishing to GitHub is a separate, explicit step.

## User Stories

1. As the owner, I want one command that produces the release image, so that releasing is repeatable.
2. As the owner, I want to be told every missing prerequisite (certificate, notary profile, tools,
   clean tree) before the long build starts, so that I do not wait to find out.
3. As the owner, I want a written, step-by-step guide to the Apple setup only I can do, so that I can
   follow it once without research.
4. As the owner, I want my credentials kept in the keychain and never in the repository, command
   arguments or logs, so that a release cannot leak them.
5. As the owner, I want a rejected notarisation to fail the release and show Apple's log, so that I
   can fix the cause.
6. As the owner, I want to rehearse the whole pipeline before I have a certificate, so that only the
   Apple steps are left untried.
7. As the owner, I want a check I can run on any image that says whether it is distributable, so
   that I never ship a rehearsal by mistake.
8. As a user, I want to open the downloaded app without a Gatekeeper warning that blocks it.
9. As a user, I want it to work on first launch without a network connection (stapled ticket).
10. As a user, I want terminals, agents, git, notifications and the HTML preview to work in the
    signed app as they do in a locally built one.
11. As a user whose agent runs `osascript` to control another app, I want macOS to ask me for
    permission instead of refusing silently.
12. As a developer, I want `scripts/bundle-macos.sh` and `--install` to keep working unchanged
    without any Apple account.

## Current state (2026-12-11)

- `scripts/bundle-macos.sh` builds `target/release/Kiln.app` (`dev.kiln.Kiln`, minimum macOS 12.0),
  one executable `Contents/MacOS/kiln`, `AppIcon.icns`, signed `codesign --deep --sign -`.
- The owner's Mac has the Command Line Tools only (`codesign`, `hdiutil`, `notarytool`, `stapler`;
  no `xcodebuild`), only the `aarch64-apple-darwin` target, and **no** code-signing identity.
- The repository is private. There are no tags and no CI.
- Desktop notifications go through `osascript` (`crates/kiln-app/src/notify.rs`).

## Implementation Decisions

**One bundle builder.** The release script reuses the bundle that `bundle-macos.sh` builds (a flag
or a shared function, whichever is smaller). The Info.plist exists in one place.

**Signing.** Release signing uses `--options runtime --timestamp`, no `--deep`: sign each nested
executable, then the bundle, then the dmg. The identity comes from `KILN_SIGN_IDENTITY`; if unset
and exactly one `Developer ID Application` identity is in the keychain, use it; otherwise stop and
list what was found.

**Entitlements** (`assets/macos/Kiln.entitlements`): only
`com.apple.security.automation.apple-events`, with `NSAppleEventsUsageDescription` in the
Info.plist, because programs run from Kiln's terminals and agents are attributed to Kiln. No JIT,
no library-validation or unsigned-memory exceptions unless the signed app demonstrably needs one;
record why next to any that is added.

**Disk image.** `hdiutil` only (no third-party tools): Kiln.app plus an `Applications` symlink,
compressed, volume name `Kiln`. No background art.

**Notarisation.** `xcrun notarytool submit --keychain-profile "$KILN_NOTARY_PROFILE"` (default
`kiln-notary`) `--wait`. Anything but `Accepted` fails and prints `notarytool log`. Then
`stapler staple` on the dmg. The app inside is notarised by the same submission; staple the app
before building the image too if offline first launch of the copied app needs it (it does: submit a
zip of the app first, staple it, then build, submit and staple the dmg).

**Rehearsal.** `--rehearse` signs ad hoc with the hardened runtime and the entitlements, skips
notarisation, and names the image `Kiln-<version>-arm64-UNNOTARISED.dmg`.

**Preflight** runs first and reports all problems at once: macOS, arm64, tools, identity, notary
profile (checked with a harmless `notarytool history`), clean git tree (`--allow-dirty` to
override), version readable.

**Verification** (`scripts/check-macos-release.sh <dmg>`, like `check-linux-package.sh`): image
mounts read-only and holds the app and symlink; `codesign --verify --strict` on app and dmg;
hardened runtime flag set; entitlements are exactly the expected set; no `get-task-allow`; bundle id,
versions and minimum macOS; architecture; no linked libraries outside `/usr/lib` and `/System`; and,
for a distributable image, `stapler validate` and `spctl -a` accepting both. It exits non-zero and
says "not distributable" for a rehearsal image unless asked to check it as one.

**Publishing.** `release-macos.sh --publish` (never the default, never in rehearsal) creates the tag
`v<version>` and a **draft** GitHub release with the dmg and its SHA-256, after verification passes.
It refuses if the tag exists.

**Guide.** `docs/releasing-macos.md`: join the Apple Developer Program; create the Developer ID
Application certificate without Xcode (certificate request from Keychain Access); create an
app-specific password; `xcrun notarytool store-credentials kiln-notary`; release; publish; what to
do when notarisation is rejected.

## Testing Decisions

Seams: the two scripts' command lines and their output.

1. Preflight failures (no identity, no profile, dirty tree), with `security`, `xcrun` and `gh`
   stubbed on `PATH`.
2. A rejected and an accepted notarisation with a stubbed `notarytool`/`stapler`, including that no
   secret is printed and that `--publish` calls `gh` only after verification.
3. A real rehearsal build, checked by the verification script.
4. Launch the rehearsal app from the mounted image with an isolated `KILN_HOME` and a port other
   than 3773: the window opens, a terminal runs a shell, a notification command works. Say what
   could not be checked.

## Out of Scope

- Intel or universal builds.
- CI release workflow, auto-update, Homebrew cask, Mac App Store.
- Clickable `UNUserNotificationCenter` notifications.
- Shipping `kiln-server` separately.
- Signing the Linux packages.

## Open questions

Each recommended answer is what this spec assumes.

1. **Which Apple team?** Needed from the owner. Without a paid Developer Program membership there is
   no notarisation, only the rehearsal.
2. **Keep the bundle id `dev.kiln.Kiln`?** Recommended: yes; Developer ID does not require owning
   the domain, and the Linux metainfo already uses it. Changing it later resets macOS permissions.
3. **Release from the owner's Mac or CI?** Recommended: the Mac for now.
4. **More entitlements for terminal programs (camera, microphone, calendars…), as Ghostty has?**
   Recommended: not until something needs one.
5. **Who can download it?** The repository is private, so a GitHub release is visible to
   collaborators only. A public download needs a decision on where to host it.
