export const Icon = ({
  name,
  external = false,
}: {
  name: string;
  external?: boolean;
}) => (
  <svg aria-hidden="true" className={external ? "external" : undefined}>
    <use href={`/media/icons.svg#${name}`} />
  </svg>
);
