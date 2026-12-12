package com.example.hello;

import android.app.Activity;
import android.os.Bundle;
import android.util.Log;
import android.widget.TextView;

/** The whole test app: one screen with one line of text, and one log line. */
public class MainActivity extends Activity {
    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        TextView view = new TextView(this);
        view.setText("Hello World from scaleway-client");
        view.setTextSize(32);
        setContentView(view);
        Log.i("HelloWorld", "Hello World from scaleway-client");
    }
}
