const MIME_BY_EXTENSION: Record<string, string> = {
  png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif",
  webp: "image/webp", pdf: "application/pdf", txt: "text/plain",
  md: "text/markdown", json: "application/json", csv: "text/csv",
  html: "text/html", svg: "image/svg+xml", wav: "audio/wav",
  mp3: "audio/mpeg", ogg: "audio/ogg", mp4: "video/mp4",
};

/** The attachment's file name, from its envelope's `name=` line. */
export function attachmentName(text: string): string {
  return /(?:^|\n)name=([^\n]+)/.exec(text)?.[1]?.trim() ?? "";
}

/**
 * Media type from a file name, so an image (e.g. a screenshot) reaches the
 * model as an image, a text file as text, and neither as an opaque blob.
 */
export function mediaTypeForName(name: string, unknown = "application/octet-stream"): string {
  const ext = name.toLowerCase().split(".").pop() ?? "";
  // Own keys only: the type of "x.constructor" was a function.
  return Object.hasOwn(MIME_BY_EXTENSION, ext) ? MIME_BY_EXTENSION[ext] : unknown;
}
