import { Button, Counter, fail, say } from '../glass/ui';
import type { FirstSyncCounts } from '../hooks/useLink';
import { copyText } from '../lib/api';

export type StatusKind = 'down' | 'miss' | 'new' | 'first';

export interface StatusProps {
  kind: StatusKind;
  onRetry?: () => void;
  onOpenChat?: () => void;
  counts?: FirstSyncCounts;
}

/**
 * Full-page or pane-scoped empty/offline/first-sync status screen.
 * Mirrors `design/Status.dc.html` and `spec/08-states.md`.
 */
export function Status({ kind, onRetry, onOpenChat, counts }: StatusProps) {
  const host = typeof window !== 'undefined' ? window.location.origin : '';

  const copyHost = async () => {
    if (await copyText(host)) {
      say('已复制');
    } else {
      fail('没有复制');
    }
  };

  if (kind === 'down') {
    return (
      <section className="blank" aria-label="连不上服务器">
        <div>
          <h1>连不上服务器</h1>
          <p>连上以后会自动打开</p>
          {onRetry && (
            <div className="go">
              <Button text="重试" main onPress={onRetry} />
            </div>
          )}
        </div>
      </section>
    );
  }

  if (kind === 'miss') {
    return (
      <section className="blank" aria-label="没有加载出来">
        <div>
          <h1>没有加载出来</h1>
          {onRetry && (
            <div className="go">
              <Button text="重试" main onPress={onRetry} />
            </div>
          )}
        </div>
      </section>
    );
  }

  if (kind === 'new') {
    return (
      <section className="blank" aria-label="还没有数据">
        <div>
          <h1>还没有数据</h1>
          <p>在 Mac 上打开 WxDbSync，填好这两项，点“立即同步”</p>
          <div className="grp">
            <div className="job">
              <span className="grow">
                <span>服务器地址</span>
                <span className="v">{host}</span>
              </span>
              <button type="button" className="run" onClick={() => void copyHost()}>
                复制
              </button>
            </div>
            <div className="job">
              <span className="grow">
                <span>Sync Token</span>
                <span className="v">部署时设置的 WX_DB_SYNC_TOKEN</span>
              </span>
            </div>
          </div>
          <p className="await" role="status">
            <span className="spin" aria-hidden="true" />
            等待第一次同步
          </p>
        </div>
      </section>
    );
  }

  const nums = [
    { k: '消息', v: counts?.messages ?? 0 },
    { k: '图片、视频与文件', v: counts?.blobs ?? 0 },
    { k: '联系人与群', v: counts?.contacts ?? 0 },
  ];

  return (
    <section className="blank" aria-label="正在接收">
      <div>
        <h1>正在接收</h1>
        <p>可以先看已经收到的部分</p>
        <dl className="recv">
          {nums.map((n) => (
            <div key={n.k}>
              <dd>
                <Counter value={n.v} />
              </dd>
              <dt>{n.k}</dt>
            </div>
          ))}
        </dl>
        {onOpenChat && (
          <div className="go">
            <Button text="打开聊天" main onPress={onOpenChat} />
          </div>
        )}
      </div>
    </section>
  );
}
