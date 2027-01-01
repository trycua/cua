/**
 * Copy text and report whether it worked. Browsers refuse it without permission or focus, and have
 * no clipboard at all on a page served over plain HTTP from another host.
 */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (error) {
    console.error('Failed to copy:', error);
    return false;
  }
}
