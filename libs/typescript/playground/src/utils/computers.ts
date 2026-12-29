import type { ComputerInfo } from '../adapters/types';
import { getComputerId, isVM, type Computer } from '../types';

/** The id of a listed cloud VM, which adapters add to their records. */
function getVmId(info: ComputerInfo): string | undefined {
  return (info as { vmId?: string | number | null }).vmId?.toString();
}

/**
 * The listed record a chat's requests use for both their destination and their credentials, or
 * undefined if the computer is no longer listed.
 * A VM's `vmId` and the `id` of another record can be equal, so each kind of id is looked up in the
 * whole list before the next one.
 * The URL saved in the chat is never used: the user may have removed that computer since.
 * TODO(cua-sdk): drive the sandbox through @trycua/cua.
 */
export function findChatComputer(
  computer: Computer,
  computers: ComputerInfo[]
): ComputerInfo | undefined {
  const id = getComputerId(computer);
  if (!id) return undefined;
  const byId = () => computers.find((c) => c.id === id);
  const byVmId = () => computers.find((c) => getVmId(c) === id);
  if (!isVM(computer)) return byId() ?? byVmId();
  return (
    byVmId() ??
    byId() ??
    (computer.id ? computers.find((c) => !c.isCustom && c.id === computer.id) : undefined)
  );
}

/** The listed record behind a `ComputerSelector` value, which is the computer's `getComputerId`. */
export function findSelectedComputer(
  value: string,
  computers: ComputerInfo[]
): ComputerInfo | undefined {
  return computers.find((c) => (getVmId(c) ?? c.id) === value);
}
