const steps: Record<string, number> = {
  ArrowLeft: -1,
  ArrowUp: -1,
  ArrowRight: 1,
  ArrowDown: 1,
};

// The item that a key moves to in a list of `count`, or undefined for any other key.
export const arrow = (key: string, index: number, count: number) => {
  if (key === "Home") {
    return 0;
  }
  if (key === "End") {
    return count - 1;
  }
  const step = steps[key];
  return step ? (index + step + count) % count : undefined;
};
