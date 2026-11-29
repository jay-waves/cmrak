const printPpi = 220;
const cssPpi = 96;
const a4ContentWidth = (210 - 2 * 12) / 25.4 * cssPpi;
const jpegQuality = 0.77;

function rasterType(image) {
  const source = image.currentSrc;
  const embedded = /^data:image\/(jpeg|png|webp|avif)[;,]/i.exec(source);
  if (embedded) return embedded[1].toLowerCase();
  if (!source) return null;
  const url = new URL(source);
  if (url.origin === 'null' || url.origin !== image.ownerDocument.location.origin) return null;
  const extension = /\.(jpe?g|png|webp|avif)$/i.exec(url.pathname)?.[1].toLowerCase();
  return extension === 'jpg' ? 'jpeg' : extension;
}

function printWidth(image) {
  // Browsers fire beforeprint before the final paper layout is available.
  const width = image.style.width || image.getAttribute('width') || '';
  const fixed = /^(\d+(?:\.\d+)?)(?:px)?$/.exec(width);
  return Math.min(a4ContentWidth, Number(fixed?.[1]) || a4ContentWidth);
}

function encode(context, image, type, width, height) {
  const canvas = context.canvas;
  canvas.width = width;
  canvas.height = height;
  context.imageSmoothingQuality = 'high';
  context.drawImage(image, 0, 0, width, height);
  if (type === 'jpeg') return canvas.toDataURL('image/jpeg', jpegQuality);

  const pixels = context.getImageData(0, 0, width, height).data;
  let translucent = 0;
  for (let offset = 3; offset < pixels.length; offset += 4) {
    if (pixels[offset] !== 255) translucent++;
  }
  // Flatten thin transparent screenshot borders onto white paper.
  if (translucent > width * height * 0.005) return canvas.toDataURL('image/png');
  if (translucent) {
    context.globalCompositeOperation = 'destination-over';
    context.fillStyle = 'white';
    context.fillRect(0, 0, width, height);
  }
  return canvas.toDataURL('image/jpeg', jpegQuality);
}

export function preparePrintImages(root, undo) {
  let context;
  for (const image of root.querySelectorAll('img')) {
    // Leave the browser's print-time source selection intact for responsive images.
    if (!image.complete || !image.naturalWidth || image.srcset || image.closest('picture')) continue;
    const type = rasterType(image);
    if (!type) continue;
    const width = Math.max(1, Math.round(Math.min(image.naturalWidth, printWidth(image) * printPpi / cssPpi)));
    if (width === image.naturalWidth && (type === 'jpeg' || type === 'png')) continue;
    const height = Math.max(1, Math.round(image.naturalHeight * width / image.naturalWidth));
    context ??= root.ownerDocument.createElement('canvas').getContext('2d', { willReadFrequently: true });
    if (!context) return;

    let replacement;
    try {
      replacement = encode(context, image, type, width, height);
    } catch {
      // The source may be unreadable to canvas or still waiting on a decode.
      continue;
    } finally {
      context.canvas.width = 0;
    }
    if (replacement === 'data:,') continue;

    const source = image.getAttribute('src');
    const style = image.getAttribute('style');
    if (!image.style.aspectRatio) {
      const ratio = `aspect-ratio: ${image.naturalWidth} / ${image.naturalHeight}`;
      image.setAttribute('style', style ? `${style}; ${ratio}` : ratio);
    }
    image.src = replacement;
    undo.push(() => {
      if (source === null) image.removeAttribute('src');
      else image.setAttribute('src', source);
      if (style === null) image.removeAttribute('style');
      else image.setAttribute('style', style);
    });
  }
}
