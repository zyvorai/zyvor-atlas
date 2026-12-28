// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//
// Markdown tables, each in its own scroll box so a wide one never scrolls the page. Columns with
// long text are marked `zv-prose`, which custom.css keeps readably wide on narrow screens.
import React, {Children, isValidElement, type ComponentProps, type ReactElement, type ReactNode} from 'react';
import MDXComponents from '@theme-original/MDXComponents';

const PROSE_CHARS = 60;

type Node = ReactElement<{children?: ReactNode; className?: string}>;

const elements = (node: ReactNode) => Children.toArray(node).filter(isValidElement) as Node[];

const textLength = (node: ReactNode): number =>
  Children.toArray(node).reduce<number>(
    (total, child) =>
      total + (isValidElement(child) ? textLength((child as Node).props.children) : String(child).length),
    0,
  );

function Table({children, ...props}: ComponentProps<'table'>) {
  const sections = elements(children);
  const prose = new Set<number>();
  for (const section of sections) {
    for (const row of elements(section.props.children)) {
      elements(row.props.children).forEach((cell, column) => {
        if (textLength(cell.props.children) > PROSE_CHARS) prose.add(column);
      });
    }
  }
  return (
    <div className="zv-table">
      <table {...props}>
        {sections.map((section) =>
          React.cloneElement(
            section,
            undefined,
            elements(section.props.children).map((row) =>
              React.cloneElement(
                row,
                undefined,
                elements(row.props.children).map((cell, column) =>
                  prose.has(column) ? React.cloneElement(cell, {className: 'zv-prose'}) : cell,
                ),
              ),
            ),
          ),
        )}
      </table>
    </div>
  );
}

export default {...MDXComponents, table: Table};
