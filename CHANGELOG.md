# Changelog

## Unreleased

- Allow beta installations to upgrade to a newer stable release.
- Preserve unchanged spelling underlines when refreshing spelling results.
- Coalesce sustained typing into one pending live preview when no resident draft is available.
- Start isolated cold live previews sooner.
- Give resident previews priority during typing and group closely spaced input.
- Warm eligible resident previews sooner and verify resident drafts after typing pauses.
- Parse edited sources in the background and refresh only changed outline rows.

## 0.1.2

- Added update checks and **Install and Restart** in About for rootless installations.
- Organized Preferences into searchable Appearance, Fonts, Editor, Preview, and General categories.
- Added a new app icon and an Open Recent Project menu. Scrip reopens the last project by default.
- Added manual Build and Cancel controls, scrollable first-pass PDFs, and restoration of the last verified page.
- Fixed live preview refreshes when imported figures or data change outside the editor.
