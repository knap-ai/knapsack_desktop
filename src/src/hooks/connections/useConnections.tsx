import { useCallback, useEffect, useState } from 'react'

import {
  Connection,
  ConnectionKeys,
  ConnectionStates,
  dateFormat,
  getConnections,
  getConnectionsStatus,
  syncedMessage,
} from 'src/api/connections'

import KNDateUtils from 'src/utils/KNDateUtils'
import { CONNECTIONS, KNLocalStorage } from 'src/utils/KNLocalStorage'
import { useGoogleConnections } from './useGoogleConnections'
import { useLocalConnections } from './useLocalConnections'
import { useMicrosoftConnections } from './useMicrosoftConnections'

export const useConnections = (initialState: Record<string, Connection> = {}) => {
  const [connections, setConnections] = useState<Record<string, Connection>>(initialState)
  const [reconnect, setReconnect] = useState<ConnectionKeys[]>([])

  const cleanReconnectKeys = useCallback(() =>{
    setReconnect([])
  }, [reconnect])

  useEffect(() => {
    if (Object.keys(connections).length === 0) {
      KNLocalStorage.getItem(CONNECTIONS).then((connectionKeys) => {
        if (connectionKeys) {
          KNLocalStorage.getItem(CONNECTIONS).then((conns) => {
            setConnections(
              conns.reduce(
              (acc: Record<string, Connection>, connKey: string) => {

                acc[connKey] = {
                  key: connKey as string,
                  state: ConnectionStates.IDLE
                }
                return acc
              },{})
            );
          })
        }
      })

    }
  }, []);

  const addConnections = useCallback(async(scopes: string[]) => {
    const localConnections = await KNLocalStorage.getItem(CONNECTIONS)
    localConnections.push(...scopes)
    KNLocalStorage.setItem(CONNECTIONS, localConnections)

    setConnections(prevState => ({
      ...prevState,
      ...scopes.reduce((acc, scope) => ({
        ...acc,
        [scope]: prevState[scope] ? prevState[scope] : { key: scope, state: ConnectionStates.IDLE },
      }), {}),
    }))
  }, [setConnections])

  const setConnectionState = useCallback((scope: string, state: ConnectionStates) => {
    setConnections(prevState => ({
      ...prevState,
      [scope]: { ...(prevState[scope] ?? {}), state },
    }))
  }, [])

  const removeConnection = useCallback((scope: ConnectionKeys) => {
    setConnections(prevState => {
      const newState = {...prevState }
      delete newState[scope]
      return newState
    });

    KNLocalStorage.getItem(CONNECTIONS).then((connectionKeys: string[]) => {
      console.log('Connection state updated:', { scope, connectionKeys })
      const filteredKeys = connectionKeys.filter((connKey) => connKey !== scope)
      console.log('Filtered connection state updated:', { scope, filteredKeys })
      KNLocalStorage.setItem(CONNECTIONS, filteredKeys)
    })
    setReconnect(prev => {
      if (!prev.includes(scope)) {
        return [...prev, scope]
      }
      return prev
    })
  }, [setConnections])

  const { syncConnections: syncGoogleConnections } =
    useGoogleConnections(setConnectionState, removeConnection)
  const { syncConnections: syncLocalConnections } = useLocalConnections(setConnectionState)
  const {syncByConnectionKey: syncMicrosoftByConnectionKey, syncConnections: syncMicrosoftConnections } =
    useMicrosoftConnections(setConnectionState, removeConnection)

  const fetchConnections = useCallback(
    async (email: string) => {
      // Connections can belong to an older local Knapsack profile after the
      // user links additional Google accounts or changes their primary login.
      // Settings already shows this aggregate inventory; use the same source
      // for background sync so a connected calendar cannot silently go stale.
      const cloudConnections = await getConnections(email, { includeAllUsers: true })
      const discoveredConnections: Record<string, Connection> = {}

      // cloudConnections is keyed by record key (scope, or scope|calEmail for
      // calendar connections).  We must iterate by record key — not by the
      // connection.key field — so multiple calendar accounts are preserved.
      for (const [recordKey, connection] of Object.entries(cloudConnections)) {
        const { id, key, state, lastSynced, syncedSince, calendarAccountEmail, ownerEmail, brokerSessionNeedsSignIn } = connection

        discoveredConnections[recordKey] = {
          id,
          key,
          state,
          calendarAccountEmail,
          ownerEmail,
          brokerSessionNeedsSignIn,
        }

        if (lastSynced != null) {
          if (typeof lastSynced === 'string') {
            discoveredConnections[recordKey].lastSynced = lastSynced
          } else {
            let lastSyncedDate = lastSynced as Date
            let syncedSinceDate = syncedSince as Date

            discoveredConnections[recordKey].lastSynced = syncedMessage[key as ConnectionKeys]
            if (key !== ConnectionKeys.LOCAL_FILES) {
              discoveredConnections[recordKey].lastSynced += KNDateUtils.formatDate(
                syncedSinceDate ? syncedSinceDate : lastSyncedDate,
                dateFormat[key as ConnectionKeys],
              )
            }
          }
        }
      }

      // Keep in-flight/status state for display without making discovery depend
      // on the current render. Callers receive the fresh IDLE inventory so a
      // missed startup event cannot strand a connected account in SYNCING.
      setConnections(currentConnections =>
        Object.fromEntries(
          Object.entries(discoveredConnections).map(([recordKey, connection]) => {
            const current = currentConnections[recordKey]
            return [
              recordKey,
              current?.state === ConnectionStates.UP_TO_DATE ||
              current?.state === ConnectionStates.SYNCING
                ? { ...connection, state: current.state }
                : connection,
            ]
          }),
        ),
      )
      return discoveredConnections
    },
    [],
  )

  // Check connections finished syncing
  useEffect(() => {
    let interval: ReturnType<typeof setTimeout> | undefined = undefined
    const syncingConnections = Object.entries(connections)
      // eslint-disable-next-line @typescript-eslint/no-unused-vars
      .filter(([_key, connection]) => connection.state === ConnectionStates.SYNCING)
      .map(([key]) => key)
    if (syncingConnections.length) {
      interval = setInterval(async () => {
        const connectionsStatus = await getConnectionsStatus()
        const finishedConnections: Record<string, Connection> = {}

        for (const syncingKey of syncingConnections) {
          // Calendar connections have keys like "google_calendar_read|email".
          // The backend status is still keyed by the base scope.
          const baseScope = syncingKey.split('|')[0]
          const backendIsDone = connectionsStatus[baseScope] === false

          if (backendIsDone) {
            finishedConnections[syncingKey] = {
              ...connections[syncingKey],
              // Provider-wide idle is not proof this exact account succeeded.
              state: ConnectionStates.IDLE,
            }
          }
        }

        if (Object.keys(finishedConnections).length > 0) {
          setConnections(prev => ({
            ...prev,
            ...Object.fromEntries(Object.entries(finishedConnections).filter(([key]) =>
              prev[key]?.state === ConnectionStates.SYNCING)),
          }))
        }
      }, 3000)
    }
    return () => {
      if (interval) {
        clearInterval(interval)
      }
    }
  }, [connections])

  const setConnectionsByKeys = useCallback((ConnectionKeys: ConnectionKeys[]) => {
    const updatedConnections = {
      ...connections,
      ...ConnectionKeys.reduce(
        (acc: Record<string, Connection>, key) => ({
          ...acc,
          [key]: { key, state: ConnectionStates.IDLE },
        }),
        {},
      ),
    }
    setConnections(_ => (updatedConnections))
    return updatedConnections
  }, [])

  const syncConnections = useCallback(
    async (email: string, updatedConnections: Record<string, Connection>) => {
      await Promise.all([
        syncGoogleConnections(email, updatedConnections),
        syncLocalConnections(updatedConnections),
        syncMicrosoftConnections(email, updatedConnections),
      ])
    },
    [syncGoogleConnections, syncLocalConnections, syncMicrosoftConnections],
  )

  const syncGoogleConnectionsByKey = useCallback(
    async (email: string, keys: ConnectionKeys[]) => {
      const subset = Object.fromEntries(
        keys.flatMap(k => Object.entries(connections).filter(([_, c]) => c.key === k))
      )
      setConnectionState(keys[0], ConnectionStates.IDLE)
      syncGoogleConnections(email, subset)
    },
    [setConnectionState, syncGoogleConnections, connections],
  )

  const syncMicrosoftConnectionsByKey = useCallback(
    async (email: string, ConnectionKeys: ConnectionKeys[]) => {
      for (const connectionKey of ConnectionKeys) {
        setConnectionState(connectionKey, ConnectionStates.IDLE)
        syncMicrosoftByConnectionKey(email, connectionKey as ConnectionKeys)
      }
    },
    [setConnectionState, syncMicrosoftByConnectionKey],
  )

  return {
    connections,
    reconnect,
    cleanReconnectKeys,
    fetchConnections,
    setConnectionState,
    setConnectionsByKeys,
    syncConnections,
    addConnections,
    syncGoogleConnectionsByKey,
    syncMicrosoftConnectionsByKey,
  }
}
