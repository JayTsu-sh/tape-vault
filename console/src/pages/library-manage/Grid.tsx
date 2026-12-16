import React from 'react';
import { HddOutlined, CheckCircleFilled, InboxOutlined } from '@ant-design/icons';
import type { Cell } from './inventory';
import styles from './style.less';
export default function Grid({
  cells,
  selected,
  click,
  pick = false,
  highlight,
}: {
  cells: Cell[];
  selected: string[];
  click: (c: Cell) => void;
  pick?: boolean;
  highlight?: (cell: Cell) => boolean;
}) {
  const active = new Set(selected);
  return (
    <div className={styles.grid}>
      {cells.map((c) => {
        const chosen = active.has(pick ? c.barcode || '' : c.zone + c.address);
        const drive = c.zone === '驱动器';
        const sharedIe = c.zone === '运维槽位';
        return (
          <button
            type="button"
            key={c.address}
            aria-pressed={chosen}
            data-highlighted={highlight && !sharedIe ? highlight(c) : undefined}
            className={[
              styles.cell,
              drive ? styles.drive : '',
              sharedIe ? styles.sharedIe : '',
              c.barcode ? styles.full : '',
              highlight && !sharedIe ? (highlight(c) ? styles.member : styles.dim) : '',
              chosen ? styles.chosen : '',
            ].join(' ')}
            disabled={pick && (!c.barcode || !!c.reason)}
            title={c.reason || c.zone + ' · 地址 ' + c.address}
            onClick={() => click(c)}
          >
            <span>
              {drive ? <HddOutlined /> : null} {c.label} {chosen && <CheckCircleFilled />}
            </span>
            <strong>
              {c.barcode ? (
                <>
                  <InboxOutlined /> {c.barcode}
                </>
              ) : (
                c.status
              )}
            </strong>
            {c.barcode && <small>{c.reason || c.media || c.status}</small>}
          </button>
        );
      })}
    </div>
  );
}
