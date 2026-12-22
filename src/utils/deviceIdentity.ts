import type { StorageDevice } from "../App";

// OS device ids such as \\.\PhysicalDrive1 are reused when disks are swapped,
// so anything tied to a specific disk must be keyed on this instead.
export function deviceIdentityKey(device: StorageDevice): string {
  const parts: (string | number)[] = [
    device.id,
    device.reportedBytes,
    device.logicalSectorSize,
  ];
  // Name and bus only stand in when the OS gives no stable ID.
  return JSON.stringify(
    device.stableId === null
      ? [...parts, null, device.name, device.busType]
      : [...parts, device.stableId],
  );
}
