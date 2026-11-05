import { memo } from "react";
import { highlightCode } from "./highlight";

export const Code = memo(function Code({ text, lang = "" }: { text: string; lang?: string }) {
  return <code dangerouslySetInnerHTML={{ __html: highlightCode(text, lang) }} />;
});
