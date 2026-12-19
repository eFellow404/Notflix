// Browser-side media intelligence facade (re-export barrel).

export {
  convertSubtitleFileToVtt,
  extractVideoMetadataAndThumbnail,
  fetchPosterInBrowser,
  generateStoryboardSprite,
  inspectVideoHeader,
  orderSelectedFiles,
} from "./client-media-video.js";
export { runBrowserIntroDetection } from "./client-media-intros.js";
