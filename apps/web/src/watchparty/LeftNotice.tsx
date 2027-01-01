// The notice the player shows after starting something else took the viewer out of a watch party (D-1075).
import { Button, Icon } from '@sideroom/ui';
import { useRouter } from '@tanstack/react-router';
import { useStore } from 'zustand';
import { useT } from '../i18n';
import './leftNotice.css';
import { leftParty } from './leftNotice';

export function LeftNotice() {
  const id = useStore(leftParty, (s) => s.id);
  return id ? <Notice id={id} /> : null;
}

function Notice({ id }: { id: string }) {
  const t = useT();
  const router = useRouter();
  return (
    <div className="wp-left" role="status">
      <span>{t('p116b.party.left')}</span>
      <Button
        size="sm"
        variant="secondary"
        onClick={() => {
          leftParty.setState({ id: null });
          router.history.push(`/cinema/party/${encodeURIComponent(id)}`);
        }}
      >
        {t('watchparty.page.rejoin')}
      </Button>
      <Button
        size="sm"
        variant="ghost"
        iconOnly
        aria-label={t('p116b.party.dismiss')}
        onClick={() => leftParty.setState({ id: null })}
      >
        <Icon name="close" size={16} />
      </Button>
    </div>
  );
}
