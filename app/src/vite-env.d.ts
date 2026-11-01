/// <reference types="vite/client" />

interface ImportMetaEnv {
  /** Set ("1") by `pnpm build:mobile` / `pnpm dev:mobile`: the Android build. */
  readonly VITE_MOBILE?: string;
}
