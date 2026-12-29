# hardware-nas adapted for a virtual machine, with the same drive layout
{ config, lib, pkgs, site-lib, ... }:

{
  imports = [ site-lib.modules-by-name.hardware-nas ];
  boot.kernelParams = [ "console=tty0" "console=ttyS0" ];
  boot.initrd.availableKernelModules = [ "virtio_net" "virtio_pci" ];
  boot.initrd.systemd.network.wait-online.extraArgs = lib.mkForce [ "-4" "--interface=eth0:routable" ];
  hardware.enableRedistributableFirmware = lib.mkForce false;
  hardware.cpu.amd.updateMicrocode = lib.mkForce false;
  networking.usePredictableInterfaceNames = lib.mkForce false;
  systemd.network.networks."10-uplink" = {
    matchConfig.Name = lib.mkForce "eth1";
    address = [ "192.168.1.1/24" ];
    networkConfig = { DHCP = lib.mkForce "no"; IPv6AcceptRA = lib.mkForce false; };
  };
}
