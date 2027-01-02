"use client";
import type { KeyboardEvent, ReactNode } from "react";

import { arrow } from "../lib/arrows.ts";

export const Tabs = ({
  id,
  label,
  className,
  selected,
  onSelect,
  children,
}: {
  id: string;
  label: string;
  className: string;
  selected: number;
  onSelect: (index: number) => void;
  children: { key: string; content: ReactNode }[];
}) => {
  const move = (event: KeyboardEvent<HTMLButtonElement>, index: number) => {
    const next = arrow(event.key, index, children.length);
    if (next === undefined) {
      return;
    }
    event.preventDefault();
    onSelect(next);
    const tabs = event.currentTarget.parentElement?.querySelectorAll("button");
    tabs?.[next]?.focus();
  };
  return (
    <div className={className} role="tablist" aria-label={label}>
      {children.map(({ key, content }, index) => (
        <button
          type="button"
          role="tab"
          key={key}
          id={`${id}-${key}`}
          aria-controls={`${id}-panel`}
          aria-selected={selected === index}
          tabIndex={selected === index ? 0 : -1}
          onClick={() => {
            onSelect(index);
          }}
          onKeyDown={(event) => {
            move(event, index);
          }}
        >
          {content}
        </button>
      ))}
    </div>
  );
};
