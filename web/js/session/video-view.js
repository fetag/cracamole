// The <video> element that renders one H.264 stream (Phase 3 Stage 0e) and
// its fitted layout: created when the first track arrives, laid out with the
// shared display fit (display-fit.js — the same geometry the classic canvas
// uses), and re-fitted whenever the mount changes size or the display mode
// changes. guac.js maps pointer coordinates onto the remote desktop with the
// same shared fit and the one remotePoint conversion.
//
// Since the VNC direct-WebSocket change the media path is RDP-only: RDP
// resizes the desktop server-side, so the fit is ~1:1 there and the mode
// (適合視窗 / 原始大小) rarely differs; the shared policy still applies so
// both visual layers can never disagree about the geometry.

import { fitGeometry } from './display-fit.js';

/**
 * Create the video view for one mount.
 *
 * @param {HTMLElement} mount  element the <video> is appended to and observed
 * @param {() => void} onLayout  fired after every layout attempt; the caller
 *     gates "the stream renders" on it
 * @param {() => string} [getFitMode]  the session's current display mode
 *     ('fit' | 'actual' | 'shrink'); defaults to 'shrink' (never enlarge)
 * @returns {{
 *   attach: (stream: MediaStream) => HTMLVideoElement,
 *   element: () => ?HTMLVideoElement,
 *   refit: () => void,
 *   dispose: () => void,
 * }}
 */
export function createVideoView(mount, onLayout, getFitMode) {
  let video = null;
  let observer = null;

  // Inline geometry is the one place this layer writes styles: it is
  // per-stream runtime data, which no class or token can express (the vendor
  // display does the same for its own canvas). Physical width/height/left/top
  // are used because Guacamole.Mouse maps pointers through offsetLeft/
  // offsetTop, which reflect exactly these layout properties.
  const layout = () => {
    if (!video || !video.videoWidth || !video.videoHeight) return;
    const geometry = fitGeometry(
      video.videoWidth,
      video.videoHeight,
      mount.clientWidth,
      mount.clientHeight,
      getFitMode ? getFitMode() : 'shrink',
    );
    if (geometry) {
      video.style.width = geometry.width + 'px';
      video.style.height = geometry.height + 'px';
      video.style.left = geometry.offsetX + 'px';
      video.style.top = geometry.offsetY + 'px';
      // Real frame dimensions exist: the video is the visual now (and
      // guac.js hides the canvas when the stream reports ready).
      video.style.visibility = 'visible';
    }
    onLayout();
  };

  const attach = stream => {
    if (!video) {
      video = document.createElement('video');
      video.className = 'terminal-video';
      video.setAttribute('aria-label', '遠端桌面畫面');
      video.autoplay = true;
      video.muted = true;
      video.playsInline = true;
      // A stream that never delivers a frame must not cover the canvas with
      // the opaque .terminal-video background: the element stays invisible
      // until real frame dimensions exist, and layout() reveals it. A hidden
      // element also receives no pointer events, so the mouse keeps flowing
      // through the canvas until the video takes over.
      video.style.visibility = 'hidden';
      video.addEventListener('loadedmetadata', layout);
      video.addEventListener('resize', layout);
      mount.append(video);
      // Re-fit when the mount itself changes size (window resize): the stream
      // resolution is fixed, so the fitted rectangle must follow the mount.
      if (typeof ResizeObserver !== 'undefined') {
        observer = new ResizeObserver(layout);
        observer.observe(mount);
      }
    }
    video.srcObject = stream;
    return video;
  };

  const dispose = () => {
    if (observer) {
      observer.disconnect();
      observer = null;
    }
    if (video) {
      video.remove();
      video = null;
    }
  };

  return {
    attach,
    element: () => video,
    // Re-run the layout with the current display mode (the session calls
    // this when the 適合視窗/原始大小 toggle changes while video is the
    // visual). A no-op before attach or after dispose.
    refit: layout,
    dispose,
  };
}
