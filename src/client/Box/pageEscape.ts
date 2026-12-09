/** A field Escape belongs to while typing in it; a checkbox is not one. */
const isTypingTarget = (target: EventTarget | null) => {
  const el = target as HTMLElement | null;
  if (!el?.tagName) return false;
  if (el.tagName === "INPUT") {
    const { type } = el as HTMLInputElement;
    return type !== "checkbox" && type !== "radio";
  }
  return (
    el.tagName === "TEXTAREA" || el.tagName === "SELECT" || el.isContentEditable
  );
};

/**
 * Whether an Escape keypress is the page's to act on: nothing handled it
 * already, nothing on top owns it (the writer, Settings and the accounts menu
 * each close on Escape themselves, and so does a dialog), and it wasn't typed
 * into a field.
 */
export const isPageEscape = (e: KeyboardEvent, overlayOpen: boolean) =>
  e.key === "Escape" &&
  !e.defaultPrevented &&
  !overlayOpen &&
  !document.querySelector('[role="dialog"], [role="alertdialog"]') &&
  !isTypingTarget(e.target);
