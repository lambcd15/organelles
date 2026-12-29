# A data drive, formatted on first use

{
  virtualisation.emptyDiskImages = [ 2048 ];
  virtualisation.fileSystems."/data" = { device = "/dev/vdb"; fsType = "ext4"; autoFormat = true; neededForBoot = true; };
}
