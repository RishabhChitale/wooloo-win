package app.wooloo.win

import android.os.Bundle
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    // enableEdgeToEdge() draws content behind the system bars but doesn't feed their size to the
    // WebView, so CSS env(safe-area-inset-bottom) stays 0 there and anything pinned to the bottom
    // (the compose bar, its status line) renders under the gesture/nav bar. Pad the content root
    // with the real bottom inset so the WebView's own viewport excludes it.
    val content = findViewById<android.view.View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(content) { view, insets ->
      val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
      view.setPadding(view.paddingLeft, view.paddingTop, view.paddingRight, bars.bottom)
      insets
    }
  }
}
