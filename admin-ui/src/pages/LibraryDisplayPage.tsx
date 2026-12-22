import LibraryDisplayPreferencesEditor from '../components/LibraryDisplayPreferencesEditor'
import { api } from '../api'
import { Card, PageHeader } from '../components/ui/primitives'

export default function LibraryDisplayPage() {
  const userId = api.getCurrentUserId()
  return (
    <div className="max-w-2xl">
      <PageHeader title="媒体库显示顺序" />
      <Card className="p-5">
        <LibraryDisplayPreferencesEditor userId={userId} />
      </Card>
    </div>
  )
}
