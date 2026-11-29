export function browserWindowFeatures(
  width: number,
  height: number,
  screen: Pick<Screen, "availWidth" | "availHeight">,
): string {
  const boundedWidth = screen.availWidth > 0 ? Math.min(width, screen.availWidth) : width;
  const boundedHeight = screen.availHeight > 0 ? Math.min(height, screen.availHeight) : height;
  return `popup=yes,width=${boundedWidth},height=${boundedHeight}`;
}
