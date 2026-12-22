export const CANCEL_NOT_ACCEPTED_MESSAGE =
  "Cancel was not accepted. If the job is still running, try again.";

// State updater that drops the cancel notice without touching real job errors.
export function clearCancelNotice(message: string | null): string | null {
  return message === CANCEL_NOT_ACCEPTED_MESSAGE ? null : message;
}
