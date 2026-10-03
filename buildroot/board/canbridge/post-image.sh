#!/bin/bash
# Assemble sdcard.img for the Wi-Fi bridge: FAT boot partition (firmware,
# kernel, DTBs, overlays, config.txt, cmdline.txt, bridge.conf) + read-only
# ext4 rootfs.
set -e

BOARD_DIR="$(dirname "$0")"
# the logger's local.conf holds the hotspot password: the bridge needs it too
LOCAL_CONF="${BOARD_DIR}/../canlogger/local.conf"
. "${BOARD_DIR}/../canlogger/local-conf.sh"

# bridge.conf on the boot partition: the repo's defaults plus the hotspot
# keys from local.conf (later keys win). The logger's wifi_ip is the bridge's
# logger_ip. Nothing else (PIN, root password) is copied.
CONF_OUT="${BINARIES_DIR}/rpi-firmware/bridge.conf"
mkdir -p "${BINARIES_DIR}/rpi-firmware"
cp "${BOARD_DIR}/bridge.conf" "${CONF_OUT}"
if [ -f "${LOCAL_CONF}" ]; then
	{
		echo
		echo "# --- from local.conf at build time ---"
		local_conf_runtime |
			grep -E '^[[:space:]]*(wifi_ssid|wifi_password|wifi_psk|wifi_country|wifi_ip)[[:space:]]*=' |
			sed -E 's/^([[:space:]]*)wifi_ip/\1logger_ip/'
	} >> "${CONF_OUT}"
fi
GENIMAGE_CFG="${BINARIES_DIR}/genimage.cfg"
GENIMAGE_TMP="${BUILD_DIR}/genimage.tmp"

FILES=()
for i in "${BINARIES_DIR}"/*.dtb "${BINARIES_DIR}"/rpi-firmware/*; do
	FILES+=( "${i#${BINARIES_DIR}/}" )
done
FILES+=( "Image" )

BOOT_FILES=$(printf '\\t\\t\\t"%s",\\n' "${FILES[@]}")
sed "s|#BOOT_FILES#|${BOOT_FILES}|" "${BOARD_DIR}/genimage.cfg.in" > "${GENIMAGE_CFG}"

trap 'rm -rf "${ROOTPATH_TMP}"' EXIT
ROOTPATH_TMP="$(mktemp -d)"
rm -rf "${GENIMAGE_TMP}"

genimage \
	--rootpath "${ROOTPATH_TMP}" \
	--tmppath "${GENIMAGE_TMP}" \
	--inputpath "${BINARIES_DIR}" \
	--outputpath "${BINARIES_DIR}" \
	--config "${GENIMAGE_CFG}"

echo
echo "SD card image: ${BINARIES_DIR}/sdcard.img"
