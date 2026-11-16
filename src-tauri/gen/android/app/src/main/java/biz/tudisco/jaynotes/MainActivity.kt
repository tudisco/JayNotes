package biz.tudisco.jaynotes

import android.content.Intent
import android.os.Bundle
import android.view.View
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import java.io.File
import org.json.JSONObject

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // A recreated activity re-delivers the same intent; queue it only once.
    if (savedInstanceState == null) queueShare(intent)
    // Keep the web UI clear of the status/navigation bars and shrink it above
    // the on-screen keyboard (edge-to-edge would draw under all three).
    ViewCompat.setOnApplyWindowInsetsListener(findViewById<View>(android.R.id.content)) { v, insets ->
      val bars = insets.getInsets(
        WindowInsetsCompat.Type.systemBars() or
          WindowInsetsCompat.Type.displayCutout() or
          WindowInsetsCompat.Type.ime()
      )
      v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
      WindowInsetsCompat.CONSUMED
    }
  }

  override fun onNewIntent(intent: Intent) {
    super.onNewIntent(intent)
    queueShare(intent)
  }

  /** Appends shared text to the inbox the Rust side turns into notes
   *  (share.rs `import_shared`, run when the web UI is visible again). */
  private fun queueShare(intent: Intent?) {
    if (intent?.action != Intent.ACTION_SEND) return
    val text = intent.getStringExtra(Intent.EXTRA_TEXT) ?: return
    val item = JSONObject()
      .put("subject", intent.getStringExtra(Intent.EXTRA_SUBJECT) ?: "")
      .put("text", text)
    File(dataDir, "share-inbox.jsonl").appendText(item.toString() + "\n")
    intent.action = null
  }
}
