import { idbGetAllDraftAttachments } from "client/lib/idbStore";

/**
 * Which files belong to the compose draft, as attachment key → filename. Kept
 * in localStorage beside the other draft fields, apart from the files
 * themselves (IndexedDB), so a draft whose files could not be stored or read
 * back still names what it lost.
 */
export type AttachmentManifest = Record<string, string>;

/** The stored files the manifest names; any other stored file is ignored. */
export const restoreDraftAttachments = async (
  manifest: AttachmentManifest
): Promise<Record<string, File>> => {
  const restored: Record<string, File> = {};
  for (const { key, file } of await idbGetAllDraftAttachments()) {
    if (key in manifest) restored[key] = file;
  }
  return restored;
};

/** Filenames the manifest lists that are not among the draft's files. */
export const missingAttachmentNames = (
  manifest: AttachmentManifest,
  attachments: Record<string, File>
): string[] =>
  Object.keys(manifest)
    .filter((key) => !(key in attachments))
    .map((key) => manifest[key]);
