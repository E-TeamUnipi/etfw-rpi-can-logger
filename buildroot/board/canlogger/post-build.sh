#!/bin/sh
# Adjust the target rootfs for a read-only root with our own init.
set -e
. "$(dirname "$0")/local-conf.sh"

# our inittab starts everything; the packages' SysV scripts are not used
rm -f "${TARGET_DIR}"/etc/init.d/S*

# dropbear: keep the host key on the rootfs (generated on first boot)
if [ -L "${TARGET_DIR}/etc/dropbear" ]; then
	rm -f "${TARGET_DIR}/etc/dropbear"
fi
mkdir -p "${TARGET_DIR}/etc/dropbear"

# fixed machine id (dbus needs one; the rootfs is read-only)
if [ ! -s "${TARGET_DIR}/etc/machine-id" ]; then
	od -An -N16 -tx1 /dev/urandom | tr -d ' \n' > "${TARGET_DIR}/etc/machine-id"
	echo >> "${TARGET_DIR}/etc/machine-id"
fi

mkdir -p "${TARGET_DIR}/boot" "${TARGET_DIR}/var/lib"

# root password from local.conf (kept out of git). Without one, root has no
# usable password and SSH needs a key.
ROOT_PW=$(local_conf root_password)
if [ -n "$ROOT_PW" ]; then
	OPENSSL=openssl
	[ -x "${HOST_DIR}/bin/openssl" ] && OPENSSL="${HOST_DIR}/bin/openssl"
	HASH=$(printf '%s' "$ROOT_PW" | "$OPENSSL" passwd -6 -stdin)
else
	HASH='*'
fi
HASH_ESC=$(printf '%s' "$HASH" | sed 's/[\/&]/\\&/g')
sed -i "s/^root:[^:]*:/root:${HASH_ESC}:/" "${TARGET_DIR}/etc/shadow"

# SSH keys: authorized_keys next to this script (kept out of git) goes into
# the image; run-dropbear adds /boot/authorized_keys at boot and puts both
# in /run/ssh, where /root/.ssh points. Not in /etc/dropbear: that must stay
# empty in the build tree, or a rebuild can't turn it back into dropbear's
# symlink before this script replaces it again.
KEYS="$(dirname "$0")/authorized_keys"
rm -rf "${TARGET_DIR}/root/.ssh" "${TARGET_DIR}/etc/dropbear/authorized_keys" "${TARGET_DIR}/usr/share/canlogger/authorized_keys"
ln -s /run/ssh "${TARGET_DIR}/root/.ssh"
if [ -s "$KEYS" ]; then
	install -D -m 0600 "$KEYS" "${TARGET_DIR}/usr/share/canlogger/authorized_keys"
fi

# An image nobody can log into is how SSH "broke" before: refuse to build one
# unless asked to (a key can still be put on the boot partition later).
if [ -z "$ROOT_PW" ] && [ ! -s "$KEYS" ]; then
	echo "post-build: no root_password in local.conf and no $KEYS:" >&2
	echo "post-build: nobody could log in over SSH. Add one of them, or set" >&2
	echo "post-build: CANLOGGER_ALLOW_NO_SSH=1 to build anyway (then put authorized_keys on the boot partition)." >&2
	[ "${CANLOGGER_ALLOW_NO_SSH:-}" = 1 ] || exit 1
fi
