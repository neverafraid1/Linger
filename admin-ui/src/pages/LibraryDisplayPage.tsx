import LibraryDisplayPreferencesEditor from '../components/LibraryDisplayPreferencesEditor'
import { api } from '../api'

export default function LibraryDisplayPage() {
  const userId = api.getCurrentUserId()
  return (
    <div>
      <h1 className="page-title">媒体库显示</h1>
      <div className="card" style={{ maxWidth: 760 }}>
        <LibraryDisplayPreferencesEditor userId={userId} />
      </div>
    </div>
  )
}
