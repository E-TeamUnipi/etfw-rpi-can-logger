#!/bin/bash
# Build a signed App Store archive and export it for TestFlight.
#
#   ios/scripts/archive.sh            # -> ios/build/export/CAN Logger.ipa
#   ios/scripts/archive.sh --upload   # also uploads it to App Store Connect
#
# The build number is the current UTC time (YYYYMMDDHHMM), so every upload is
# newer than the last. Signing is automatic with the team in project.yml;
# Xcode must be signed in to that account (Xcode → Settings → Accounts).
set -euo pipefail

cd "$(dirname "$0")/.."
upload=no
[[ ${1:-} == --upload ]] && upload=yes

xcodegen -q
build=$(date -u +%Y%m%d%H%M)
archive=build/CANLogger.xcarchive
rm -rf "$archive" build/export

xcodebuild -project CANLogger.xcodeproj -scheme CANLogger -configuration Release \
  -destination 'generic/platform=iOS' -archivePath "$archive" -allowProvisioningUpdates \
  CURRENT_PROJECT_VERSION="$build" archive | grep -E 'error:|warning: .*\.swift|ARCHIVE' || true
[[ -d $archive ]] || { echo "archive failed (run without the grep to see why)" >&2; exit 1; }

opts=build/ExportOptions.plist
cat > "$opts" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>method</key><string>app-store-connect</string>
  <key>destination</key><string>$([[ $upload == yes ]] && echo upload || echo export)</string>
  <key>signingStyle</key><string>automatic</string>
  <key>manageAppVersionAndBuildNumber</key><false/>
  <key>testFlightInternalTestingOnly</key><false/>
</dict></plist>
EOF

# Xcode's IPA step runs rsync and breaks with Homebrew's rsync 3.x first in PATH
PATH=/usr/bin:$PATH xcodebuild -exportArchive -archivePath "$archive" -exportPath build/export \
  -exportOptionsPlist "$opts" -allowProvisioningUpdates
echo "build $build: $([[ $upload == yes ]] && echo 'uploaded to App Store Connect (TestFlight processes it in a few minutes)' || echo "build/export/")"
