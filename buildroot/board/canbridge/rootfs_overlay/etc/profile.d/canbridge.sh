# shell conveniences for debugging on the bridge
alias log='logread -f'
alias rw='mount -o remount,rw / && echo "rootfs is WRITABLE, run ro when done"'
alias ro='sync && mount -o remount,ro / && echo "rootfs read-only"'
alias bootrw='mount -o remount,rw /boot'
alias bootro='sync && mount -o remount,ro /boot'
echo "CAN logger Wi-Fi bridge - Wi-Fi: wpa_cli status | leases: cat /run/dnsmasq.leases | logs: logread -f"
