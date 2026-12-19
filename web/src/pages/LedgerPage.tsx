import { useEffect, useState } from 'preact/hooks';
import { apiJson, navigate, qs } from '../lib/api';
import { useQuery } from '../lib/query';
import type {
  DateRangeValue,
  LedgerSubroute,
  LedgerSummaryResponse,
  ShowToastFn,
} from '../lib/ui-types';
import { SegmentedControl } from '../components/Motion';
import { DateRangePillPicker } from '../components/DateRangePicker';
import { ExportFormatPill } from './ledger/LedgerControls';
import { LedgerEntriesView } from './ledger/LedgerEntriesView';
import { LedgerTransfersView } from './ledger/LedgerTransfersView';
import { LedgerRedPacketsView } from './ledger/LedgerRedPacketsView';

export function LedgerPage({
  subroute = 'entries',
  showToast,
}: {
  subroute?: LedgerSubroute;
  showToast?: ShowToastFn;
}) {
  const [month, setMonth] = useState('all');
  const [currency, setCurrency] = useState('CNY');
  const [dateRange, setDateRange] = useState<DateRangeValue>({ after: null, before: null });

  const handleDateRangeChange = (next: DateRangeValue) => {
    setDateRange(next);
    if (next.after || next.before) setMonth('all');
  };

  const handleMonthChange = (nextMonth: string) => {
    setMonth(nextMonth);
    if (nextMonth !== 'all') setDateRange({ after: null, before: null });
  };

  const hasDateRange = Boolean(dateRange.after || dateRange.before);
  const activeMonth = !hasDateRange && month && month !== 'all' ? month : '';
  const summaryUrl = `/api/ledger/summary${qs({
    currency,
    month: activeMonth,
    after: dateRange.after,
    before: dateRange.before,
  })}`;

  const summaryQuery = useQuery<LedgerSummaryResponse>(
    summaryUrl,
    (signal) => apiJson<LedgerSummaryResponse>(summaryUrl, { signal }),
    { staleTimeMs: 30_000, keepPreviousData: true }
  );
  const summary = summaryQuery.data ?? null;

  useEffect(() => {
    if (summary?.currencies?.length && !summary.currencies.includes(currency)) {
      setCurrency(summary.currencies[0]);
    }
  }, [summary?.currencies, currency]);

  const counts = summary?.counts || { entries: 0, transfers: 0, red_packets: 0, issues: 0 };

  const switchSub = (v: LedgerSubroute) => {
    if (v === 'entries') navigate('/ledger');
    else if (v === 'transfers') navigate('/ledger/transfers');
    else navigate('/ledger/red-packets');
  };

  return (
    <div class="page-scroll">
      <div class="page-inner">
        <div class="page-head">
          <div>
            <h1 class="page-title">账单</h1>
          </div>
          <div style={{ display: 'flex', gap: '10px', flexWrap: 'wrap', alignItems: 'center' }}>
            <DateRangePillPicker
              align="right"
              after={dateRange.after}
              before={dateRange.before}
              onChange={handleDateRangeChange}
            />
            {subroute === 'entries' && (
              <ExportFormatPill
                from={dateRange.after}
                to={dateRange.before}
                onExported={(fmt) =>
                  showToast?.(`已开始导出 ${fmt === 'beancount' ? 'Beancount' : 'CSV'} 账单`)
                }
              />
            )}
          </div>
        </div>

        <div style={{ marginBottom: '22px', maxWidth: '460px' }}>
          <SegmentedControl
            ariaLabel="账单分类"
            value={subroute}
            onChange={switchSub}
            items={[
              { value: 'entries', label: '账单流水', count: counts.entries },
              { value: 'transfers', label: '转账', count: counts.transfers },
              { value: 'red-packets', label: '红包', count: counts.red_packets },
            ]}
          />
        </div>

        {subroute === 'entries' ? (
          <LedgerEntriesView
            month={month}
            activeMonth={activeMonth}
            currency={currency}
            dateRange={dateRange}
            summary={summary}
            onChangeMonth={handleMonthChange}
            onChangeCurrency={setCurrency}
          />
        ) : subroute === 'transfers' ? (
          <LedgerTransfersView dateRange={dateRange} />
        ) : (
          <LedgerRedPacketsView dateRange={dateRange} />
        )}
      </div>
    </div>
  );
}
