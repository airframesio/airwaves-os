#!/bin/bash
#
# Airwaves OS - Hardware Extension
# Handles: SDR udev rules, kernel module blacklist, driver packages
#

function extension_prepare_config__airwaves_hardware() {
	display_alert "Preparing Airwaves OS hardware support" "${EXTENSION}" "info"
}

function user_config__airwaves_hardware_packages() {
	display_alert "Adding hardware support packages" "${EXTENSION}" "info"
	# librtlsdr0 is named librtlsdr2 in newer Ubuntu (Noble+)
	# Use rtl-sdr which pulls the correct versioned library automatically
	add_packages_to_rootfs libusb-1.0-0 rtl-sdr usbutils pciutils
	# Temperature, fan and voltage sensors (`sensors`, read by the manager too)
	add_packages_to_rootfs lm-sensors
}

function post_family_tweaks__airwaves_hardware_setup() {
	display_alert "Configuring Airwaves OS hardware support" "${EXTENSION}" "info"

	# Install udev rules for SDR devices
	display_alert "Installing SDR udev rules" "${EXTENSION}" "info"
	cat > "${SDCARD}/etc/udev/rules.d/90-airwaves-sdr.rules" << 'UDEV_EOF'
# Airwaves OS - SDR Device Rules
# Ensures SDR devices are accessible without root and creates stable symlinks

# RTL-SDR (RTL2832U)
SUBSYSTEM=="usb", ATTR{idVendor}=="0bda", ATTR{idProduct}=="2838", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="0bda", ATTR{idProduct}=="2832", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# RTL-SDR Blog V4
SUBSYSTEM=="usb", ATTR{idVendor}=="0bda", ATTR{idProduct}=="2838", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# Airspy Mini / Airspy R2
SUBSYSTEM=="usb", ATTR{idVendor}=="1d50", ATTR{idProduct}=="60a1", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# Airspy HF+
SUBSYSTEM=="usb", ATTR{idVendor}=="03eb", ATTR{idProduct}=="800c", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# HackRF One / HackRF Pro
SUBSYSTEM=="usb", ATTR{idVendor}=="1d50", ATTR{idProduct}=="6089", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# SDRplay RSP1 / RSP1A / RSP2 / RSPduo / RSPdx / RSP1B / RSPdx-R2
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="2500", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="3000", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="3010", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="3020", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="3030", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="3050", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="1df7", ATTR{idProduct}=="3060", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# FlightAware Pro Stick / Pro Stick Plus
SUBSYSTEM=="usb", ATTR{idVendor}=="0bda", ATTR{idProduct}=="2838", MODE="0666", GROUP="plugdev", TAG+="uaccess"

# Funcube Dongle Pro / Pro+
SUBSYSTEM=="usb", ATTR{idVendor}=="04d8", ATTR{idProduct}=="fb31", MODE="0666", GROUP="plugdev", TAG+="uaccess"
SUBSYSTEM=="usb", ATTR{idVendor}=="04d8", ATTR{idProduct}=="fb56", MODE="0666", GROUP="plugdev", TAG+="uaccess"
UDEV_EOF

	# usbfs buffer memory: the kernel's 16 MB default runs out with several
	# SDRs (libusb falls back from zero-copy buffers, then transfers fail).
	# 0 removes the limit; the manager also sets it at start for older images.
	display_alert "Raising the usbfs buffer limit" "${EXTENSION}" "info"
	cat > "${SDCARD}/etc/tmpfiles.d/airwaves-usbfs.conf" << 'USBFS_EOF'
# Airwaves OS - no usbfs buffer limit, so many SDRs can stream at once
w /sys/module/usbcore/parameters/usbfs_memory_mb - - - - 0
USBFS_EOF

	# Blacklist kernel modules that conflict with SDR usage
	display_alert "Installing SDR kernel module blacklist" "${EXTENSION}" "info"
	cat > "${SDCARD}/etc/modprobe.d/airwaves-sdr-blacklist.conf" << 'BLACKLIST_EOF'
# Airwaves OS - Prevent DVB/TV drivers from claiming SDR devices
# These kernel modules interfere with userspace SDR access

blacklist dvb_usb_rtl28xxu
blacklist dvb_usb_rtl2832u
blacklist rtl2832
blacklist rtl2830
blacklist dvb_usb_v2
blacklist r820t
blacklist rtl2832_sdr
blacklist dvb_core
# SDRplay RSP1 (and clones): the kernel's msi2500/msi001 V4L2 driver
# claims it, and then SDRplay's API can't open it.
blacklist msi2500
blacklist msi001
BLACKLIST_EOF

	# Sensor drivers: probed once at first boot on x86 (airwaves-sensors-setup;
	# ARM boards get theirs from the device tree).
	display_alert "Installing airwaves-sensors service" "${EXTENSION}" "info"
	run_host_command_logged cp "${SDCARD}"/opt/airwaves/config/templates/systemd-airwaves-sensors.service "${SDCARD}"/etc/systemd/system/airwaves-sensors.service
	chroot_sdcard systemctl --no-reload enable airwaves-sensors.service

	display_alert "Hardware support configured" "${EXTENSION}" "info"
}
