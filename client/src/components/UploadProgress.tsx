export function UploadProgress({ label, fraction }: { label: string; fraction: number }) {
  return (
    <div className="upload-progress">
      {label} {Math.floor(fraction * 100)}%
      <progress aria-label={label} value={fraction} max={1} />
    </div>
  );
}
