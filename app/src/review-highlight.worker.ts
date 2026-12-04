import { highlightDiff } from "./highlight";
import type { DiffFile } from "./diff";

self.onmessage = ({ data }: MessageEvent<DiffFile[]>) => {
  self.postMessage(data.map((file) => file.hunks.map((hunk) => highlightDiff(hunk.lines, file.path))));
};
