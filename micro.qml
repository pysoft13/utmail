// Demande d'accès au micro : Ubuntu Touch n'affiche pas la fenêtre « Autoriser »
// par-dessus UTmail (Wayland), mais sait l'afficher sur une fenêtre Qt.
import QtQuick 2.9
import QtQuick.Window 2.2
import io.thp.pyotherside 1.4

Window {
    id: win
    visible: true
    width: Screen.width
    height: Screen.height
    color: "#11131a"

    Column {
        anchors.centerIn: parent
        width: parent.width * 0.85
        spacing: win.width / 12

        Text {
            width: parent.width
            wrapMode: Text.WordWrap
            horizontalAlignment: Text.AlignHCenter
            color: "white"
            font.pixelSize: win.width / 20
            text: "UTmail a besoin du micro pour la dictée.\nTouchez « Autoriser » quand la demande apparaît."
        }
        Rectangle {
            anchors.horizontalCenter: parent.horizontalCenter
            width: parent.width / 2
            height: win.width / 8
            radius: 8
            color: "#2a3040"
            Text { anchors.centerIn: parent; text: "Annuler"; color: "white"; font.pixelSize: win.width / 22 }
            MouseArea { anchors.fill: parent; onClicked: Qt.quit() }
        }
    }

    Python {
        Component.onCompleted: {
            addImportPath(Qt.resolvedUrl("."))
            importModule("micro", function() { call("micro.ask", [], function() { Qt.quit() }) })
        }
        onError: console.log("[DICTEE] python : " + traceback)
    }
}
